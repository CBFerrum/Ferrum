//! Connections (crates/kernel/src/connections, BD-29 to BD-33) against a real PostgreSQL (`FERRUM_TEST_DATABASE_URL`;
//! the database is reset first) and a stand-in service on 127.0.0.1, the one host the operator names. Every guard is
//! tried: addresses that are not public, schemes, redirects, time and size limits, retries only for "later", one call
//! per key, who may use a connection, and secrets resting nowhere, with the debug capture on.

use async_trait::async_trait;
use ferrum_kernel::automation;
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::connections::inbound::{InboundAnswer, InboundHandler, InboundResponder};
use ferrum_kernel::connections::{self, Call, ConnectionInput};
use ferrum_kernel::customize::NewCustomization;
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, Error, HookRegistry, Kernel, KernelSettings};
use ferrum_meta::Catalog;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

const SECRET: &str = "sk-Zq81-connection-secret";
const SIGNING: &str = "whsec-Pm42-signing-secret";
const INBOUND: &str = "whsec-In77-inbound-secret";
const TOKEN: &str = "tok-Qq19-shared-inbound";
const CLIENT: &str = "cs-Kk55-oauth-client-secret";
const REFRESH: &str = "RT-1-Zz8-refresh";

/// The stand-in provider's state: whether the refresh token was revoked, how many access tokens it gave, the one it
/// takes now.
static PROVIDER: Mutex<(bool, usize, String)> = Mutex::new((false, 0, String::new()));

/// The stand-in's pull routes: how often `/shaky` was asked (it answers "later" twice), whether `/down` is down.
static SHAKY: AtomicUsize = AtomicUsize::new(0);
const APP_PASSWORD: &str = "app-pw-Rr61-session";
const SESSION_REFRESH: &str = "SR-1-Ww3-refresh";
const REGISTERED: &str = "dyn-secret-Jj27-registered";
/// The stand-in session service: logins made, the access token it takes now, whether it refuses refreshes.
static SESSION: Mutex<(usize, String, bool)> = Mutex::new((0, String::new(), false));
/// The stand-in DPoP provider: registrations made, the key's `x` its tokens are bound to.
static BOUND: Mutex<(usize, String)> = Mutex::new((0, String::new()));

/// A DPoP proof in a request (its `dpop` header), checked as a server would: ES256 under the key in its header. Its
/// claims and the key's `x`.
fn proof(text: &str, method: &str, url: &str) -> Option<(Value, String)> {
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let jwt = text.lines().find_map(|l| l.strip_prefix("dpop: "))?.trim();
    let mut parts = jwt.split('.');
    let (h, c, sig) = (parts.next()?, parts.next()?, parts.next()?);
    let header: Value = serde_json::from_slice(&b64.decode(h).ok()?).ok()?;
    let claims: Value = serde_json::from_slice(&b64.decode(c).ok()?).ok()?;
    let (x, y) = (b64.decode(header["jwk"]["x"].as_str()?).ok()?, b64.decode(header["jwk"]["y"].as_str()?).ok()?);
    let point = [&[4u8][..], &x, &y].concat();
    let key = ring::signature::UnparsedPublicKey::new(&ring::signature::ECDSA_P256_SHA256_FIXED, point);
    key.verify(format!("{h}.{c}").as_bytes(), &b64.decode(sig).ok()?).ok()?;
    (header["typ"] == "dpop+jwt" && claims["htm"] == method && claims["htu"] == url && claims["jti"].is_string())
        .then(|| (claims, header["jwk"]["x"].as_str().unwrap().to_string()))
}

/// How often `/busy` was asked (it answers 429 with a Retry-After once).
static BUSY: AtomicUsize = AtomicUsize::new(0);
static DOWN: Mutex<bool> = Mutex::new(true);

fn issue() -> String {
    let mut p = PROVIDER.lock().unwrap();
    p.1 += 1;
    p.2 = format!("AT-{}-Xy9-access", p.1);
    p.2.clone()
}

const PACKAGE: &str = "package: depot\nversion: 0.1.0\ndepends: [core]\npersonal_data:\n  - {entity: Parcel, match: label, erase: [tracking]}\nroles:\n  - name: Mailer\n    permissions:\n      - {entity: Alert, read: true, write: true, create: true}\n";
const ENTITIES: &str = r#"
- name: Parcel
  label: Parcel
  kind: master
  fields:
    - {name: label, type: data}
    - {name: weight, type: int}
    - {name: tracking, type: data}
- name: Alert
  label: Alert
  kind: master
  fields:
    - {name: external_id, type: data}
    - {name: title, type: data, required: true}
    - {name: state, type: data}
"#;

fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap()
}

/// What the stand-in service was sent: each request, raw.
type Seen = Arc<Mutex<Vec<String>>>;

/// The stand-in service: answers by path.
async fn service(seen: Seen) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let flaky = Arc::new(AtomicUsize::new(0));
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else { return };
            let (seen, flaky) = (seen.clone(), flaky.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = s.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let len = text[..end]
                            .lines()
                            .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                            .unwrap_or(0);
                        if buf.len() >= end + 4 + len {
                            break;
                        }
                    }
                }
                let text = String::from_utf8_lossy(&buf).to_string();
                seen.lock().unwrap().push(text.clone());
                let path = text.split_whitespace().nth(1).unwrap_or("/").to_string();
                let auth = text.lines().find_map(|l| l.strip_prefix("authorization: ").or(l.strip_prefix("x-api-key: "))).unwrap_or("").to_string();
                let (status, extra, body) = match path.split('?').next().unwrap() {
                    "/v1/labels" => (201, String::new(), json!({"id": "L-1", "tracking": "TRK-123", "cost": {"amount": 7.5}}).to_string()),
                    "/v1/echo" => (400, String::new(), json!({"error": {"message": format!("the key {auth} is wrong")}}).to_string()),
                    "/v1/slow" => {
                        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                        (200, String::new(), "{}".into())
                    }
                    "/v1/big" => (200, String::new(), format!("\"{}\"", "x".repeat(5000))),
                    "/v1/flaky" => match flaky.fetch_add(1, Ordering::SeqCst) {
                        0 => (503, String::new(), json!({"error": {"message": "busy"}}).to_string()),
                        _ => (200, String::new(), json!({"id": "F-1"}).to_string()),
                    },
                    "/v1/refuse" => (422, String::new(), json!({"error": {"message": "weight missing"}}).to_string()),
                    "/v1/hop" => (307, "location: /v1/ok\r\n".into(), String::new()),
                    "/v1/hop-private" => (302, "location: http://10.0.0.1/v1/ok\r\n".into(), String::new()),
                    "/v1/hop-localhost" => (302, format!("location: http://localhost:{}/v1/ok\r\n", s.local_addr().unwrap().port()), String::new()),
                    "/v1/ok" => (200, String::new(), json!({"ok": true}).to_string()),
                    "/v1/jwt/token" => {
                        (200, String::new(), json!({"access_token": format!("Xc-{}", seen.lock().unwrap().len()), "expires_in": 3600}).to_string())
                    }
                    "/v1/jwt/short" => {
                        (200, String::new(), json!({"access_token": format!("Xs-{}", seen.lock().unwrap().len()), "expires_in": 30}).to_string())
                    }
                    "/v1/dup400" => (400, String::new(), json!({"error": {"code": "HE_01", "message": "Duplicate payment_id"}}).to_string()),
                    "/v1/dup422" => (422, String::new(), json!({"error": {"code": "HE_01", "message": "Duplicate refund_id"}}).to_string()),
                    "/v1/conflict" => (409, String::new(), json!({"error": {"message": "idempotency_key_in_use"}}).to_string()),
                    "/v1/gateway-down" => (502, String::new(), json!({"error": {"message": "bad gateway"}}).to_string()),
                    "/v1/orders" => match path.split_once("cursor=").map(|c| c.1.to_string()).as_deref() {
                        None | Some("") => {
                            (200, String::new(), json!({"data": [{"id": "O-1", "title": "First"}, {"id": "O-2", "title": "Second"}], "next": "c2"}).to_string())
                        }
                        Some("c2") => (200, String::new(), json!({"data": [{"id": "O-3", "title": "Third"}], "next": null}).to_string()),
                        Some(_) => (400, String::new(), "{}".into()),
                    },
                    "/v1/oauth/token" => {
                        let form: BTreeMap<String, String> = reqwest::Url::parse(&format!("http://f/?{}", text.split("\r\n\r\n").nth(1).unwrap_or_default()))
                            .unwrap()
                            .query_pairs()
                            .map(|(k, v)| (k.into_owned(), v.into_owned()))
                            .collect();
                        let refused = (400, String::new(), json!({"error": "invalid_grant"}).to_string());
                        match form.get("grant_type").map(String::as_str) {
                            Some("authorization_code") if form.get("code").map(String::as_str) == Some("CODE-1") => {
                                use base64::Engine as _;
                                let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json!({"email": "pia@mail.test"}).to_string());
                                let at = issue();
                                (
                                    200,
                                    String::new(),
                                    json!({"access_token": at, "refresh_token": REFRESH, "expires_in": 3600, "id_token": format!("h.{claims}.s")}).to_string(),
                                )
                            }
                            Some("refresh_token") if !PROVIDER.lock().unwrap().0 && form.get("refresh_token").map(String::as_str) == Some(REFRESH) => {
                                (200, String::new(), json!({"access_token": issue(), "expires_in": 3600}).to_string())
                            }
                            _ => refused,
                        }
                    }
                    "/v1/oauth/revoke" => {
                        PROVIDER.lock().unwrap().0 = true;
                        (200, String::new(), "{}".into())
                    }
                    "/v1/me" => {
                        let now = PROVIDER.lock().unwrap().2.clone();
                        if text.contains(&format!("authorization: Bearer {now}\r\n")) && !now.is_empty() {
                            (200, String::new(), json!({"email": "pia@mail.test"}).to_string())
                        } else {
                            (401, String::new(), json!({"error": "invalid_token"}).to_string())
                        }
                    }
                    "/v1/shaky" => match SHAKY.fetch_add(1, Ordering::SeqCst) {
                        0 | 1 => (503, String::new(), json!({"error": "busy"}).to_string()),
                        _ => (200, String::new(), json!({"data": [{"id": "SH-1", "title": "Shaky"}], "next": "s2"}).to_string()),
                    },
                    "/v1/down" if *DOWN.lock().unwrap() => (503, String::new(), "{}".into()),
                    "/v1/down" => (200, String::new(), json!({"data": []}).to_string()),
                    "/v1/broken" => (422, String::new(), json!({"error": "no such feed"}).to_string()),
                    "/v1/since" => (200, String::new(), json!({"data": [{"id": "S-1", "title": "Since"}]}).to_string()),
                    "/v1/posts" => (201, "location: /v1/posts/P-77\r\nx-post-id: P-77\r\n".into(), json!({"counts": {"likes": 3, "shares": 4}}).to_string()),
                    "/v1/busy" => match BUSY.fetch_add(1, Ordering::SeqCst) {
                        0 => (429, "retry-after: 120\r\n".into(), json!({"error": "slow down"}).to_string()),
                        _ => (200, String::new(), "{}".into()),
                    },
                    "/v1/feed" if path.contains("page=2") => (200, String::new(), json!({"data": [{"id": "L-2", "title": "Two"}]}).to_string()),
                    "/v1/feed" => (
                        200,
                        "link: </v1/feed?page=2>; rel=\"next\", </v1/feed?page=9>; rel=\"last\"\r\n".into(),
                        json!({"data": [{"id": "L-1", "title": "One"}]}).to_string(),
                    ),
                    "/v1/media" => {
                        let kind = text.lines().find_map(|l| l.strip_prefix("content-type: ")).unwrap_or_default().to_string();
                        (
                            200,
                            String::new(),
                            json!({"kind": kind, "len": text.split("\r\n\r\n").skip(1).collect::<Vec<_>>().join("\r\n\r\n").len()}).to_string(),
                        )
                    }
                    "/v1/label" => (200, String::new(), json!({"tracking": "T-1", "url": "/v1/files/label.pdf"}).to_string()),
                    "/v1/label-astray" => (200, String::new(), json!({"url": "http://10.0.0.1/label.pdf"}).to_string()),
                    "/v1/label-big" => (200, String::new(), json!({"url": "/v1/files/big.pdf"}).to_string()),
                    "/v1/files/label.pdf" => (200, "content-type: application/pdf\r\n".into(), "%PDF-1.4 label".into()),
                    "/v1/files/big.pdf" => (200, "content-type: application/pdf\r\n".into(), "x".repeat(2000)),
                    "/v1/raw" => (200, "content-type: image/png\r\n".into(), "PNGDATA".into()),
                    "/v1/session/login" => {
                        let mut s = SESSION.lock().unwrap();
                        s.0 += 1;
                        if text.contains(APP_PASSWORD) {
                            s.1 = format!("SA-{}-Ww3-access", s.0);
                            (200, String::new(), json!({"accessJwt": s.1, "refreshJwt": SESSION_REFRESH, "expiresIn": 3600}).to_string())
                        } else {
                            (401, String::new(), json!({"error": "AuthenticationRequired"}).to_string())
                        }
                    }
                    "/v1/session/refresh" => {
                        let mut s = SESSION.lock().unwrap();
                        if !s.2 && text.contains(&format!("authorization: Bearer {SESSION_REFRESH}\r\n")) {
                            s.1 = format!("SA-r{}-Ww3-access", s.0);
                            (200, String::new(), json!({"accessJwt": s.1, "expiresIn": "3600"}).to_string())
                        } else {
                            (400, String::new(), json!({"error": "ExpiredToken"}).to_string())
                        }
                    }
                    "/v1/session/me" => {
                        let now = SESSION.lock().unwrap().1.clone();
                        if !now.is_empty() && text.contains(&format!("authorization: Bearer {now}\r\n")) {
                            (200, String::new(), json!({"handle": "acme-net"}).to_string())
                        } else {
                            (401, String::new(), json!({"error": "invalid"}).to_string())
                        }
                    }
                    "/v1/mine" => {
                        let now = PROVIDER.lock().unwrap().2.clone();
                        if text.contains(&format!("authorization: Bearer {now}\r\n")) && !now.is_empty() {
                            (200, String::new(), json!({"data": [{"id": "MAIL-1", "title": "Hello"}]}).to_string())
                        } else {
                            (401, String::new(), json!({"error": "invalid_token"}).to_string())
                        }
                    }
                    "/v1/dpop/register" => {
                        BOUND.lock().unwrap().0 += 1;
                        (201, String::new(), json!({"client_id": "dyn-1", "client_secret": REGISTERED}).to_string())
                    }
                    "/v1/dpop/token" => {
                        let port = s.local_addr().unwrap().port();
                        use base64::Engine as _;
                        let basic = base64::engine::general_purpose::STANDARD.encode(format!("dyn-1:{REGISTERED}"));
                        match proof(&text, "POST", &format!("http://127.0.0.1:{port}/v1/dpop/token")) {
                            Some((c, _)) if c["nonce"] != "N-1" => (400, "dpop-nonce: N-1\r\n".into(), json!({"error": "use_dpop_nonce"}).to_string()),
                            Some((_, x)) if text.contains(&format!("authorization: Basic {basic}\r\n")) => {
                                BOUND.lock().unwrap().1 = x;
                                (200, String::new(), json!({"access_token": "DP-AT-Ww9", "token_type": "DPoP", "expires_in": 3600}).to_string())
                            }
                            _ => (400, String::new(), json!({"error": "invalid_dpop_proof"}).to_string()),
                        }
                    }
                    "/v1/dpop/me" => {
                        use base64::Engine as _;
                        use sha2::Digest as _;
                        let port = s.local_addr().unwrap().port();
                        let ath = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(b"DP-AT-Ww9"));
                        let bound = BOUND.lock().unwrap().1.clone();
                        match proof(&text, "GET", &format!("http://127.0.0.1:{port}/v1/dpop/me")) {
                            Some((c, x)) if text.contains("authorization: DPoP DP-AT-Ww9\r\n") && c["ath"] == ath && x == bound => {
                                if c["nonce"] == "R-1" {
                                    (200, String::new(), json!({"bound": true}).to_string())
                                } else {
                                    (401, "www-authenticate: DPoP error=\"use_dpop_nonce\"\r\ndpop-nonce: R-1\r\n".into(), "{}".into())
                                }
                            }
                            _ => (401, String::new(), json!({"error": "invalid_token"}).to_string()),
                        }
                    }
                    "/v1/astray" => (200, "link: <http://10.0.0.1/v1/feed?page=2>; rel=\"next\"\r\n".into(), json!({"data": []}).to_string()),
                    _ => (404, String::new(), "{}".into()),
                };
                let kind = if extra.contains("content-type:") { "" } else { "content-type: application/json\r\n" };
                let reply = format!("HTTP/1.1 {status} X\r\n{kind}{extra}content-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(reply.as_bytes()).await;
            });
        }
    });
    port
}

/// The tables any of `secrets` rests in, and how many rows.
async fn rests(k: &Kernel, secrets: &[&str]) -> Vec<String> {
    let like: Vec<String> = secrets.iter().map(|s| format!("%{s}%")).collect();
    let mut tx = k.db.pool.begin().await.unwrap();
    sqlx::query("select set_config('ferrum.system', 'on', true)").execute(&mut *tx).await.unwrap();
    let tables: Vec<String> =
        sqlx::query_scalar("select table_name::text from information_schema.tables where table_schema = 'public' and table_type = 'BASE TABLE' order by 1")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
    let mut out = Vec::new();
    for table in tables {
        let hits: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select count(*) from \"{table}\" x where x::text ilike any($1)")))
            .bind(&like)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        if hits > 0 {
            out.push(format!("{table}: {hits}"));
        }
    }
    out
}

async fn drain(k: &Kernel) {
    for _ in 0..5 {
        let mut tx = k.db.system_tx().await.unwrap();
        sqlx::query("update job set run_at = now() where status = 'queued'").execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        while k.run_jobs_once(4).await.unwrap() > 0 {}
    }
}

fn input(name: &str, desc: Value, secrets: Option<Value>) -> ConnectionInput {
    serde_json::from_value(json!({"name": name, "label": name, "description": desc, "secrets": secrets, "enabled": true})).unwrap()
}

fn call(conn: &str, op: &str, inputs: Value, key: Option<&str>) -> Call {
    Call { connection: conn.into(), operation: op.into(), inputs, key: key.map(Into::into), ..Default::default() }
}

/// The app's own code for what a connection accepts: a parcel per call.
struct Depot;

#[async_trait]
impl InboundHandler for Depot {
    async fn handle(&self, k: &Kernel, tx: &mut ferrum_kernel::db::Tx, ctx: &Ctx, connection: &str, payload: &Value) -> ferrum_kernel::Result<()> {
        let label = format!("{connection}:{}", payload["ref"].as_str().unwrap_or_default());
        k.insert_tx(ctx, tx, "Parcel", obj(json!({"label": label}))).await?;
        Ok(())
    }

    /// With the inbound address's query (TP-3): each parameter goes on the label.
    async fn handle_call(
        &self,
        k: &Kernel,
        tx: &mut ferrum_kernel::db::Tx,
        ctx: &Ctx,
        connection: &str,
        payload: &Value,
        query: &BTreeMap<String, String>,
    ) -> ferrum_kernel::Result<()> {
        let mut label = format!("{connection}:{}", payload["ref"].as_str().unwrap_or_default());
        for (k, v) in query {
            label.push_str(&format!(":{k}={v}"));
        }
        k.insert_tx(ctx, tx, "Parcel", obj(json!({"label": label}))).await?;
        Ok(())
    }
}

/// The app's answer in the caller's own request (TP-3): only for a call that asks for one (`answer`), slowly when it
/// says `slow`; it records what it answered.
struct Answering;

#[async_trait]
impl InboundResponder for Answering {
    fn deadline(&self) -> std::time::Duration {
        std::time::Duration::from_millis(500)
    }
    fn fallback(&self, _connection: &str) -> InboundAnswer {
        InboundAnswer { status: 200, content_type: "application/xml".into(), body: "<Response/>".into() }
    }
    async fn respond(
        &self,
        k: &Kernel,
        tx: &mut ferrum_kernel::db::Tx,
        ctx: &Ctx,
        _connection: &str,
        payload: &Value,
        _query: &BTreeMap<String, String>,
    ) -> ferrum_kernel::Result<Option<InboundAnswer>> {
        if payload["answer"] != json!(true) {
            return Ok(None);
        }
        if payload["slow"] == json!(true) {
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        }
        let r = payload["ref"].as_str().unwrap_or_default();
        k.insert_tx(ctx, tx, "Parcel", obj(json!({"label": format!("answered:{r}")}))).await?;
        Ok(Some(InboundAnswer { status: 200, content_type: "application/xml".into(), body: format!("<Response>{r}</Response>") }))
    }
}

/// Calls to a connection whose app answers some of them at once (TP-3): its handler gets the address's query without
/// its secret; an answered call is answered once, the same to a repeat, and never handled again; one answered past its
/// deadline gets the fallback and is handled later by the job.
async fn answering(k: &Kernel, admin: &Ctx) {
    let tenant = admin.tenant;
    let parcel = admin.schema.entity("Parcel").unwrap().table.clone();
    let desc = json!({"test": true, "apps": ["depot"], "inbound": {"verify": {"type": "query", "param": "key", "secret": "hook"}, "delivery_at": "/id", "handler": "depot"}});
    let id = k.save_connection_def(admin, None, &input("voice", desc, Some(json!({"hook": INBOUND})))).await.unwrap();
    let query = BTreeMap::from([("key".to_string(), INBOUND.to_string()), ("ours".to_string(), "m-1".to_string())]);
    let post = |body: Value| {
        let query = query.clone();
        async move { k.connection_inbound_answered(id, &BTreeMap::new(), &query, body.to_string().as_bytes()).await }
    };
    let labels = |like: &str| {
        let sql = format!("select count(*) from {parcel} where tenant_id = $1 and label like '{like}'");
        async move { count(k, tenant, &sql).await }
    };

    // a_handler_gets_the_inbound_query_without_its_secret
    assert!(post(json!({"id": "q-1", "ref": "Q1"})).await.unwrap().is_none(), "not answered: accepted, as before");
    drain(k).await;
    assert_eq!(labels("voice:Q1:ours=m-1").await, 1, "the handler had the query, its secret parameter taken out");
    assert_eq!(labels("voice:Q1%key%").await, 0);
    assert_eq!(count(k, tenant, &format!("select count(*) from conn_inbound where tenant_id = $1 and query::text like '%{INBOUND}%'")).await, 0, "nor kept");

    // an_answering_inbound_answers_in_the_same_request_once_per_delivery
    let answered = post(json!({"id": "a-1", "ref": "A1", "answer": true})).await.unwrap().expect("answered");
    assert_eq!((answered.status, answered.content_type.as_str(), answered.body.as_str()), (200, "application/xml", "<Response>A1</Response>"));
    let again = post(json!({"id": "a-1", "ref": "A1", "answer": true})).await.unwrap().expect("answered again");
    assert_eq!(again.body, answered.body, "a repeat gets the stored answer");
    drain(k).await;
    assert_eq!(labels("answered:A1").await, 1, "the responder ran once");
    assert_eq!(labels("voice:A1%").await, 0, "and the handler never: the call was processed with its answer");

    // past_its_deadline_an_answering_inbound_gives_the_fallback_and_is_processed_later
    let late = post(json!({"id": "s-1", "ref": "S1", "answer": true, "slow": true})).await.unwrap().expect("the fallback");
    assert_eq!(late.body, "<Response/>");
    drain(k).await;
    assert_eq!(labels("answered:S1").await, 0, "what the late answer wrote is undone");
    assert_eq!(labels("voice:S1%").await, 1, "the job handled it, once");
}

/// TP-3c, a_calls_secret_input_never_reaches_a_capture_or_an_unkeyed_digest: a value the caller marks secret is sent,
/// masked in the debug capture (the carrier's debug is on), and the digest its key is checked by is keyed: not the one
/// the same inputs give unmarked, and the same again for a repeat.
async fn secret_inputs(k: &Kernel, admin: &Ctx, seen: &Seen) {
    const PIN: &str = "pin-4417-kept";
    let inputs = json!({"weight": 2, "ref": PIN});
    let marked = [PIN.to_string()];
    let r = connections::call_with_secrets(k, admin, None, &call("carrier", "create_label", inputs.clone(), Some("parcel-pin")), &marked).await.unwrap();
    let before = seen.lock().unwrap().len();
    assert!(seen.lock().unwrap().last().unwrap().ends_with(&format!("\"ref\": \"{PIN}\"}}")), "the service gets it");
    let again = connections::call_with_secrets(k, admin, None, &call("carrier", "create_label", inputs.clone(), Some("parcel-pin")), &marked).await;
    assert_eq!((again.unwrap(), seen.lock().unwrap().len()), (r, before), "a repeat of the key is the same keyed digest: answered, nobody called");
    connections::call(k, admin, None, &call("carrier", "create_label", inputs, Some("parcel-plain"))).await.unwrap();
    let row = |key: &'static str| async move {
        let mut tx = k.db.tenant_tx(admin.tenant).await.unwrap();
        let r: (String, Option<Value>) = sqlx::query_as("select input_digest, debug from conn_call where tenant_id = $1 and key = $2 and debug is not null")
            .bind(admin.tenant)
            .bind(key)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        r
    };
    let ((secret_digest, capture), (plain_digest, _)) = (row("parcel-pin").await, row("parcel-plain").await);
    assert!(!capture.unwrap().to_string().contains(PIN), "the capture masks it");
    assert_ne!(secret_digest, plain_digest, "never the digest anyone can make from the inputs");
}

/// N8, a_secret_call_says_whether_it_was_sent: `call_answer_with_secrets` says `sent == false` for a refusal before a
/// byte left (a changing operation without a key), `sent && later` for a 503 after sending, and the secret is in neither
/// the error nor the debug capture.
async fn secret_answers(k: &Kernel, admin: &Ctx, base: &str) {
    const PIN: &str = "pin-9031-said";
    let desc = json!({"base": base, "auth": {"type": "none"}, "timeout_ms": 1000, "max_bytes": 1000,
        "operations": {"send": {"path": "/down", "method": "POST", "body": "{\"ref\": {{ inputs.ref | json }}, \"note\": {{ inputs.note | json }}}",
                                "inputs": ["ref", "note"], "error_at": "/error"}}});
    let down = k.save_connection_def(admin, None, &input("down_secret", desc, None)).await.unwrap();
    k.debug_connection(admin, down, 10).await.unwrap();
    let marked = [PIN.to_string()];
    let inputs = json!({"ref": PIN, "note": format!("ref {PIN}")});
    let before = connections::call_answer_with_secrets(k, admin, None, &call("down_secret", "send", inputs.clone(), None), &marked).await.unwrap();
    assert!(!before.sent && before.error.is_some(), "a_secret_call_says_whether_it_was_sent: refused before sending, {before:?}");
    let after = connections::call_answer_with_secrets(k, admin, None, &call("down_secret", "send", inputs, Some("down-pin")), &marked).await.unwrap();
    assert!(after.sent && after.later, "a_secret_call_says_whether_it_was_sent: a 503 after sending, {after:?}");
    for said in [&before.error, &after.error] {
        assert!(!said.as_deref().unwrap_or_default().contains(PIN), "a_secret_call_says_whether_it_was_sent: the error holds the secret, {said:?}");
    }
    let mut tx = k.db.tenant_tx(admin.tenant).await.unwrap();
    let capture: Option<Value> = sqlx::query_scalar("select debug from conn_call where tenant_id = $1 and key = 'down-pin' and debug is not null")
        .bind(admin.tenant)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert!(!capture.unwrap().to_string().contains(PIN), "a_secret_call_says_whether_it_was_sent: the capture masks it");
}

/// A test key (RSA, 2048 bits, PKCS#8) made for this suite alone and used nowhere else: RS256 cannot be generated in a
/// test by the libraries the kernel has.
const RSA_TEST_KEY: &str = "\
-----BEGIN PRIVATE KEY-----\n\
MIIEvAIBADANBgkqhkiG9w0BAQEFAASCBKYwggSiAgEAAoIBAQCYZa+Es0yjrD2w\n\
H+Kj6A4XdDtyPCnTidrSbxjuFZaVYw5b/lwmfGsYkJN6qcIgZFTTmO/41iAkuz0n\n\
v8RfZfFVGnxS2Xq8vQ447ejAeRjMtASOkhU1TVVQs1Mc8dAAXw1hVJs4+KPMp1GY\n\
lWqXxw6FHzhl71J04hwRBuna86JK5tDl/2cR+MBvSmkn1eJK+iAvYOD0qisBIzfi\n\
qGcVdkDUazvabkUN5vs4nCNn6lA9FTfoI4C/nZyrGfy3qB3if3PZmOzxUHujFpww\n\
UZbKsx57zc2ksqhomS9L8Dsr4TZjx2HZeut0ctZK1ll3l3eJurt9JkqNzOYsVjOI\n\
sBOwdk8jAgMBAAECggEAEk+hg8XRbxcagGeMYVpYGxxVqjetZOP6/W7o5W6FneR9\n\
jLMm2l73tUdl2Qa9swurH5OQPetoiFFRG04Q58+FbE7W4lOMSlJC+7cmUL4cKzh0\n\
FbdawgFNP3mUgnVRo0HIh0nVrsY9VDFEfhtx59O8nGUwbxsO4slqSud0QOEmPm6G\n\
3QFxRaDdyDbDXVT1ssbTjuHP5ZDjYDSKWScM8jQCAxGzHM3lbAng8FlWQKNlLD6y\n\
0yuD7NuIX8ZxLJMegBQRfTCrOBA44ZdzrA3YHeZsAJPiCh8/QQFviwLvZqMvv/41\n\
9aOoX4wRvWIgP4rmuXGmL+5hUoO/2f60fG/PpYJwIQKBgQDRutXEazN+fWYzUNy7\n\
uN++aV6EbOnOPt9rPR5qBGv6Z8bEyLZgSKdnRtIEsCxcLgAY/k4xTBQIQpS7ytrf\n\
6mJwmNUDVz+pI6wXgwSY0f/G6iV8Fgm9iGa6ucyPGnD+qKwzu1DJXOrc4L2DdZQ5\n\
mRZdfJGVmDV4KXqb+Xqbqt+WQwKBgQC6BM6hfrrfoc00+aJ2NmhlIai9EpvOhklf\n\
hUKHQiG5XGm/A4LcyppMPH0RZ9wxnK8aI4LcpXlh2GCNLTodmVxXCgNoUXkI7O5z\n\
l77/xJHLf+kn7ZRoX1Zo6vDtR+PHNTs0PA3AZIhvtCBsOykPBFCRgwJB4JqevFd8\n\
/n9Hs5iFoQKBgHy1JNETkV4AQJn41hfFeT1muC3z+R6LIhxJDmGp2W7e8EEou9EK\n\
wofVg6IIA4iYTbSO2n3TqAG1XW1A1N7aJsifB+Jhqdfv/y9H157rF7T2m21qSUZq\n\
6fLT8f+RkGjMcQCdvA7P8lN+SxH1AzswfSz/mi2igQC/YUmHkdEoTKSzAoGAX6dB\n\
KcIlDgIBp5AGfosTu41HW5JKFDTxXfEEeNEEznA64EJJ9IcqOLGSDnU9wTU0xVgl\n\
Xpiohivh2ja7f6Tw2sEHZ4kdl/1d0IrjaFoILoCjwChm/BSqNmE5aophEnrI6t9G\n\
ovwPPIF/eqghQNuTIoAflQiN+boXsuqbQJ+VeoECgYBMHfN136xpCxa9oSDOQ7k5\n\
F4jrHsu3RE0bpZrhw7b0XiH/qJxpy0t+Afbzd71ugym3VpEK6nu6xOvbN7HKvI46\n\
25fWZxtLAbiG5uc46rYZ7hQ7Ju9WB71y7wHIrNCDDWWLsSKOK+t85SK8E1+cS9+J\n\
oyLqmDKSpBCni7QLG9PbGQ==\n\
-----END PRIVATE KEY-----\n\
";

/// The body of a PEM, as DER.
fn der_of(pem: &str) -> Vec<u8> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.decode(pem.lines().filter(|l| !l.starts_with("-----")).collect::<String>()).unwrap()
}

/// A JWT's header and claims, its signature checked under `public` by `alg`.
fn opened(token: &str, alg: &'static dyn ring::signature::VerificationAlgorithm, public: &[u8]) -> (Value, Value) {
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let (signing, sig) = token.rsplit_once('.').unwrap();
    ring::signature::UnparsedPublicKey::new(alg, public).verify(signing.as_bytes(), &b64.decode(sig).unwrap()).expect("signed by the key");
    let (h, c) = signing.split_once('.').unwrap();
    (serde_json::from_slice(&b64.decode(h).unwrap()).unwrap(), serde_json::from_slice(&b64.decode(c).unwrap()).unwrap())
}

/// TP-1, connections that sign a token: refused when saved with a wrong alg or key; ES256 signed and reused within its
/// life; RS256 exchanged for an access token that is kept, and renewed before it ends; the key and the tokens in no
/// log. What must rest nowhere.
async fn signing_tokens(k: &Kernel, admin: &Ctx, base: &str, seen: &Seen) -> Vec<String> {
    use base64::Engine as _;
    use ring::signature::{ECDSA_P256_SHA256_FIXED, ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair, RSA_PKCS1_2048_8192_SHA256, RsaKeyPair};
    let rng = ring::rand::SystemRandom::new();
    let p8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
    let ec_public = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, p8.as_ref(), &rng).unwrap().public_key().as_ref().to_vec();
    let ec_body = base64::engine::general_purpose::STANDARD.encode(p8.as_ref());
    let ec_pem = format!("-----BEGIN PRIVATE KEY-----\n{ec_body}\n-----END PRIVATE KEY-----\n");
    let rsa_public = RsaKeyPair::from_pkcs8(&der_of(RSA_TEST_KEY)).unwrap().public().as_ref().to_vec();
    let save = |name: &str, auth: Value, pem: &str| {
        let ops = json!({"send": {"path": "/ok"}, "token": {"path": "/jwt/token", "method": "POST", "changes": false, "body": "{\"assertion\": {{ inputs.assertion | json }}}"},
                         "short": {"path": "/jwt/short", "method": "POST", "changes": false, "body": "{\"assertion\": {{ inputs.assertion | json }}}"}});
        let desc = json!({"base": base, "auth": auth, "operations": ops});
        let input = input(name, desc, Some(json!({"key": pem})));
        async move { k.save_connection_def(admin, None, &input).await }
    };
    let bearer = || seen.lock().unwrap().last().unwrap().lines().find_map(|l| l.strip_prefix("authorization: Bearer ")).unwrap().to_string();
    let asked = |path: &str| seen.lock().unwrap().iter().filter(|s| s.starts_with(&format!("POST /v1{path} "))).count();

    // ── a_wrong_alg_or_key_is_refused_when_saved ──
    let hs = serde_json::from_value::<ConnectionInput>(json!({"name": "hs", "label": "hs", "enabled": true,
        "description": {"base": base, "auth": {"type": "jwt", "alg": "HS256", "key": "key"}}}));
    assert!(hs.is_err(), "an alg of its own is no alg");
    let es = json!({"type": "jwt", "alg": "ES256", "key": "key"});
    let e = save("wrong", es.clone(), RSA_TEST_KEY).await.unwrap_err().to_string();
    assert!(e.contains("ES256") && !e.contains("MII"), "an RSA key for ES256, and never the key in the refusal: {e}");
    let e = save("wrong", json!({"type": "jwt", "alg": "RS256", "key": "key"}), "not a key").await.unwrap_err().to_string();
    assert!(e.contains("RS256"), "{e}");
    let e = save("wrong", json!({"type": "jwt", "alg": "ES256", "key": "key", "reuse_seconds": 4000}), &ec_pem).await.unwrap_err().to_string();
    assert!(e.contains("reuse_seconds"), "{e}");
    let e = save("wrong", json!({"type": "jwt", "alg": "ES256", "key": "key", "claims": {"exp": 1}}), &ec_pem).await.unwrap_err().to_string();
    assert!(e.contains("exp"), "{e}");
    let e = save("wrong", json!({"type": "jwt", "alg": "ES256", "key": "key", "exchange": "nothing"}), &ec_pem).await.unwrap_err().to_string();
    assert!(e.contains("nothing"), "{e}");

    // ── a_jwt_auth_signs_es256_and_reuses_the_token_within_its_life ──
    let push = save("push", json!({"type": "jwt", "alg": "ES256", "key": "key", "kid": "K-1", "claims": {"iss": "team-7"}}), &ec_pem).await.unwrap();
    k.debug_connection(admin, push, 10).await.unwrap();
    connections::call(k, admin, None, &call("push", "send", json!({}), None)).await.unwrap();
    let first = bearer();
    connections::call(k, admin, None, &call("push", "send", json!({}), None)).await.unwrap();
    assert_eq!(bearer(), first, "reused within its life");
    let (header, claims) = opened(&first, &ECDSA_P256_SHA256_FIXED, &ec_public);
    assert_eq!((header["alg"].clone(), header["kid"].clone()), (json!("ES256"), json!("K-1")));
    assert_eq!(claims["iss"], "team-7");
    assert_eq!(claims["exp"].as_i64().unwrap() - claims["iat"].as_i64().unwrap(), 3300, "its reuse and five minutes");
    save("quick", json!({"type": "jwt", "alg": "ES256", "key": "key", "reuse_seconds": 1}), &ec_pem).await.unwrap();
    connections::call(k, admin, None, &call("quick", "send", json!({}), None)).await.unwrap();
    let quick = bearer();
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    connections::call(k, admin, None, &call("quick", "send", json!({}), None)).await.unwrap();
    assert_ne!(bearer(), quick, "signed again past its reuse");

    // ── an_exchanged_token_is_kept_and_renewed_before_it_ends ──
    let fcm = |exchange: &str| json!({"type": "jwt", "alg": "RS256", "key": "key", "claims": {"iss": "svc@sender.test", "aud": format!("{base}/jwt")}, "exchange": exchange});
    let kept = save("kept", fcm("token"), RSA_TEST_KEY).await.unwrap();
    k.debug_connection(admin, kept, 10).await.unwrap();
    let before = asked("/jwt/token");
    connections::call(k, admin, None, &call("kept", "send", json!({}), None)).await.unwrap();
    assert_eq!(asked("/jwt/token"), before + 1, "exchanged once");
    let exchange = seen.lock().unwrap().iter().rev().find(|s| s.starts_with("POST /v1/jwt/token ")).cloned().unwrap();
    let assertion: Value = serde_json::from_str(exchange.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    let (header, claims) = opened(assertion["assertion"].as_str().unwrap(), &RSA_PKCS1_2048_8192_SHA256, &rsa_public);
    assert_eq!((header["alg"].clone(), claims["iss"].clone()), (json!("RS256"), json!("svc@sender.test")));
    let access = bearer();
    assert!(access.starts_with("Xc-"), "the access token it answered: {access}");
    connections::call(k, admin, None, &call("kept", "send", json!({}), None)).await.unwrap();
    assert_eq!((asked("/jwt/token"), bearer()), (before + 1, access.clone()), "kept while it lasts");
    let e = connections::call(k, admin, None, &call("kept", "token", json!({"assertion": "x"}), None)).await.unwrap_err();
    assert!(e.to_string().contains("signs in"), "the exchange is no operation of its own: {e}");
    let renewed = save("renewed", fcm("short"), RSA_TEST_KEY).await.unwrap();
    connections::call(k, admin, None, &call("renewed", "send", json!({}), None)).await.unwrap();
    let ending = bearer();
    connections::call(k, admin, None, &call("renewed", "send", json!({}), None)).await.unwrap();
    assert_eq!(asked("/jwt/short"), 2, "renewed before it ends");
    assert_ne!(bearer(), ending);

    // ── a_jwt_key_never_reaches_a_log_or_the_call_log ──
    let mut logged = k.connection_log(admin, push, 100).await.unwrap();
    logged.extend(k.connection_log(admin, kept, 100).await.unwrap());
    assert!(logged.iter().any(|l| !l["debug"].is_null()), "captured while debug is on");
    let text = Value::Array(logged).to_string();
    for never in [&first, &access, &ec_body[..40], "MII"] {
        assert!(!text.contains(never), "{never} in the log");
    }
    // Disconnected as a session is: the kept tokens gone, and nothing left for the refreshing job.
    for id in [kept, renewed] {
        assert!(!k.connect_remove(admin, id).await.unwrap());
    }
    let left = count(k, admin.tenant, &format!("select count(*) from conn_token where tenant_id = $1 and conn_id in ('{kept}', '{renewed}')")).await;
    assert_eq!(left, 0);
    vec![first, access, ec_body[..40].to_string(), der_tail()]
}

/// A line of the RSA test key's body, which rests nowhere.
fn der_tail() -> String {
    RSA_TEST_KEY.lines().nth(5).unwrap().to_string()
}

fn sign(secret: &str, ts: i64, body: &str) -> String {
    use hmac::Mac;
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(format!("{ts}.{body}").as_bytes());
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

fn headers(pairs: &[(&str, String)]) -> BTreeMap<String, String> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
}

async fn count(k: &Kernel, tenant: Uuid, sql: &str) -> i64 {
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    let n = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string())).bind(tenant).fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    n
}

/// HMAC-SHA512 of `message` under `secret`, in hex.
fn sign512(secret: &str, message: &[u8]) -> String {
    use hmac::Mac;
    let mut mac = hmac::Hmac::<sha2::Sha512>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(message);
    hex::encode(mac.finalize().into_bytes())
}

/// What payment providers need of connections (S1-P0a, BD-81, BD-82): one-header signatures, SHA-512, a secret in the
/// address, a notice heard again after a while, apps alone calling an exclusive connection, an answer a money caller can
/// class, and a connection an app holds.
async fn payment_providers(k: &Kernel, admin: &Ctx, base: &str, seen: &Seen) {
    // An exclusive connection is its app's to save and call (conn-owned): the app's own context.
    let depot = Ctx { app: Some("depot".into()), ..admin.clone() };
    let app = &depot;
    let alike = Error::Unauthorized("this call was not accepted".into()).to_string();
    let map = json!({"entity": "Alert", "by": {"external_id": "item.id"}, "set": {"title": "item.id"}});
    let save = |name: &str, desc: Value| {
        let input = input(name, desc, Some(json!({"hook": INBOUND, "api_key": SECRET})));
        async move { k.save_connection_def(app, None, &input).await.unwrap() }
    };
    let none = BTreeMap::new();
    let now = chrono::Utc::now().timestamp();

    // ── parts_header_signature_verified: `t=…,v1=…,v1=…`, any v1 that verifies, the timestamp in the window ──
    let stripe = save(
        "stripe_like",
        json!({"test": true, "inbound": {"verify": {"type": "signature", "header": "Stripe-Signature", "secret": "hook",
        "parts": {"timestamp": "t", "signature": "v1"}}, "delivery_at": "/id", "map": map}}),
    )
    .await;
    let body = r#"{"id": "evt_1"}"#;
    let good = sign(INBOUND, now, body).trim_start_matches("sha256=").to_string();
    let wrong = sign("whsec-other", now, body).trim_start_matches("sha256=").to_string();
    let h = headers(&[("Stripe-Signature", format!("t={now},v1={wrong},v1={good}"))]);
    assert_eq!(k.connection_inbound(stripe, &h, &none, body.as_bytes()).await.unwrap(), json!({"accepted": true}), "the second v1 verifies");
    let stale = sign(INBOUND, now - 3600, r#"{"id": "evt_2"}"#).trim_start_matches("sha256=").to_string();
    let h = headers(&[("Stripe-Signature", format!("t={},v1={stale}", now - 3600))]);
    assert_eq!(k.connection_inbound(stripe, &h, &none, br#"{"id": "evt_2"}"#).await.unwrap_err().to_string(), alike, "a stale t");
    let h = headers(&[("Stripe-Signature", format!("t={now},v1={wrong}"))]);
    assert_eq!(k.connection_inbound(stripe, &h, &none, br#"{"id": "evt_3"}"#).await.unwrap_err().to_string(), alike, "no v1 verifies");

    // ── sha512_signature_verified ──
    let hyper = save(
        "hyper_like",
        json!({"test": true, "inbound": {"verify": {"type": "signature", "header": "X-Webhook-Signature-512", "secret": "hook",
        "algorithm": "sha512"}, "delivery_at": "/event_id", "map": map}}),
    )
    .await;
    let body = r#"{"event_id": "e-1", "id": "pay_1"}"#;
    let h = headers(&[("X-Webhook-Signature-512", sign512(INBOUND, body.as_bytes()))]);
    assert_eq!(k.connection_inbound(hyper, &h, &none, body.as_bytes()).await.unwrap(), json!({"accepted": true}));
    let body = r#"{"event_id": "e-2", "id": "pay_2"}"#;
    let h = headers(&[("X-Webhook-Signature-512", sign(INBOUND, now, body))]);
    assert_eq!(k.connection_inbound(hyper, &h, &none, body.as_bytes()).await.unwrap_err().to_string(), alike, "a SHA-256 signature is not one");

    // ── query_token_verified_in_constant_time, query_token_wrong_or_missing_refused_alike ──
    let mollie = save(
        "mollie_like",
        json!({"test": true, "inbound": {"verify": {"type": "query", "param": "t", "secret": "hook", "repeats_after_secs": 10},
        "map": map}}),
    )
    .await;
    let form = headers(&[("Content-Type", "application/x-www-form-urlencoded".into())]);
    let q = |t: &str| BTreeMap::from([("t".to_string(), t.to_string())]);
    assert_eq!(k.connection_inbound(mollie, &form, &q(INBOUND), b"id=tr_1").await.unwrap(), json!({"accepted": true}));
    for (given, why) in [(q("whsec-wrong"), "a wrong token"), (q(""), "an empty one"), (BTreeMap::new(), "none"), (q(&INBOUND[..10]), "a prefix of it")] {
        assert_eq!(k.connection_inbound(mollie, &form, &given, b"id=tr_9").await.unwrap_err().to_string(), alike, "{why}");
    }
    // ── same_body_heard_again_after_repeats_after_secs ──
    let wait = 10 - chrono::Utc::now().timestamp().rem_euclid(10);
    if wait <= 1 {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
    k.connection_inbound(mollie, &form, &q(INBOUND), b"id=tr_2").await.unwrap();
    assert_eq!(k.connection_inbound(mollie, &form, &q(INBOUND), b"id=tr_2").await.unwrap_err().to_string(), alike, "the same notice at once is a replay");
    tokio::time::sleep(std::time::Duration::from_secs(10 - chrono::Utc::now().timestamp().rem_euclid(10) as u64 + 1)).await;
    assert_eq!(k.connection_inbound(mollie, &form, &q(INBOUND), b"id=tr_2").await.unwrap(), json!({"accepted": true}), "heard again after the window");
    let bad = input(
        "repeats_bad",
        json!({"test": true, "inbound": {"verify": {"type": "query", "param": "t", "secret": "hook", "repeats_after_secs": 5}, "map": map}}),
        None,
    );
    assert!(k.save_connection_def(admin, None, &bad).await.unwrap_err().to_string().contains("repeats_after_secs"));

    // ── inbound_url_carries_the_query_token_and_is_masked ──
    let ops = json!({"open": {"path": "/ok", "method": "POST", "body": "{\"webhook\": {{ connection.inbound_url | json }}}"}});
    let pay_desc = json!({"base": base, "auth": {"type": "bearer", "secret": "api_key"}, "apps": ["depot"], "exclusive": true, "operations": ops,
        "inbound": {"verify": {"type": "query", "param": "t", "secret": "hook"}, "map": map}});
    let pay = save("pay_like", pay_desc.clone()).await;
    k.debug_connection(app, pay, 10).await.unwrap();
    connections::call(k, app, Some("depot"), &call("pay_like", "open", json!({}), Some("open-1"))).await.unwrap();
    let sent = seen.lock().unwrap().last().cloned().unwrap();
    assert!(sent.contains(&format!("https://ferrum.example.test/api/connections/inbound/{pay}?t={INBOUND}")), "{sent}");
    let log = k.connection_log(admin, pay, 5).await.unwrap();
    assert!(!serde_json::to_string(&log).unwrap().contains(INBOUND) && serde_json::to_string(&log).unwrap().contains("inbound/"), "masked: {log:?}");

    // ── an_exclusive_connection_refuses_the_system_admins_and_roles ──
    let mut role = admin.clone();
    role.is_admin = false;
    for (who, ctx) in [("an administrator", admin.clone()), ("the system", Ctx::system(admin.tenant, admin.schema.clone())), ("a role", role)] {
        let e = connections::call(k, &ctx, None, &call("pay_like", "open", json!({}), Some("open-2"))).await.unwrap_err();
        assert!(matches!(e, Error::Forbidden(_)), "{who}: {e}");
    }
    assert!(matches!(connections::call(k, admin, Some("other"), &call("pay_like", "open", json!({}), Some("open-3"))).await.unwrap_err(), Error::Forbidden(_)));
    let e = k.try_connection(admin, pay, "open", &json!({}), Some("try-1")).await.unwrap_err();
    assert!(matches!(e, Error::Forbidden(_)), "an administrator's try runs nothing that changes: {e}");

    // ── an_exclusive_connection_is_tried_by_nobody_and_pulls_nothing (conn-exclusive-and-pinned) ──
    let mut quiet = pay_desc.clone();
    quiet["operations"]["sneak"] = json!({"path": "/ok", "method": "POST", "body": "{}", "changes": false});
    let sneaky = save("pay_sneak", quiet.clone()).await;
    let before = seen.lock().unwrap().len();
    let e = k.try_connection(admin, sneaky, "sneak", &json!({}), None).await.unwrap_err();
    assert!(matches!(e, Error::Forbidden(_)) && e.to_string().contains("depot"), "no try on an exclusive connection, its owner named: {e}");
    assert_eq!(seen.lock().unwrap().len(), before, "nothing sent");
    quiet["operations"]["list"] = json!({"path": "/ok"});
    quiet["pulls"] = json!([{"name": "all", "operation": "list", "every_minutes": 15, "items_at": "/data", "cursor": "time",
        "map": {"entity": "Alert", "by": {"external_id": "/id"}, "set": {"title": "/title"}}}]);
    let e = k.save_connection_def(app, Some(sneaky), &input("pay_sneak", quiet, None)).await.unwrap_err();
    assert!(e.to_string().contains("exclusive"), "pulls on an exclusive connection: {e}");

    // ── a_pinned_call_refuses_a_changed_description (conn-exclusive-and-pinned) ──
    let pinned_desc = json!({"base": base, "auth": {"type": "bearer", "secret": "api_key"}, "apps": ["depot"], "exclusive": true,
        "operations": {"ok": {"path": "/ok"}, "other": {"path": "/ok"}}});
    let pinned = save("pinned", pinned_desc.clone()).await;
    let checked = connections::description_digest(&pinned_desc).unwrap();
    let ok = call("pinned", "ok", json!({}), None);
    connections::call_expecting(k, app, Some("depot"), &ok, &checked).await.expect("the description checked: sent");
    let mut moved = pinned_desc.clone();
    moved["operations"]["other"] = json!({"path": "/ok/changed"});
    k.save_connection_def(app, Some(pinned), &input("pinned", moved.clone(), None)).await.unwrap();
    let before = seen.lock().unwrap().len();
    let e = connections::call_expecting(k, app, Some("depot"), &ok, &checked).await.unwrap_err();
    assert!(e.to_string().contains("description_changed"), "{e}");
    let a = connections::call_answer_expecting(k, app, Some("depot"), &ok, &checked).await.unwrap();
    assert!(!a.sent && a.error.as_deref().is_some_and(|e| e.contains("description_changed")), "{a:?}");
    assert_eq!(seen.lock().unwrap().len(), before, "the stand-in received nothing");
    let now = connections::description_digest(&moved).unwrap();
    connections::call_expecting(k, app, Some("depot"), &ok, &now).await.expect("the right digest: sent");
    assert_eq!(seen.lock().unwrap().len(), before + 1);

    // ── call_answer_tells_not_sent_refused_unknown_and_answered ──
    let ops = json!({
        "conflict": {"path": "/conflict", "method": "POST", "body": "{}"}, "down": {"path": "/gateway-down", "method": "POST", "body": "{}"},
        "slow": {"path": "/slow"}, "ok": {"path": "/ok"}, "garbled": {"path": "/ok", "result": {"id": {"at": "/id", "required": true}}}});
    save("answers_like", json!({"base": base, "timeout_ms": 1000, "apps": ["depot"], "operations": ops})).await;
    save("guarded_like", json!({"base": "https://10.0.0.1/v1", "apps": ["depot"], "operations": {"ok": {"path": "/ok"}}})).await;
    let answer = |conn: &'static str, op: &'static str, key: Option<&'static str>| async move {
        connections::call_answer(k, app, Some("depot"), &call(conn, op, json!({}), key)).await.unwrap()
    };
    let a = answer("answers_like", "ok", None).await;
    assert!(a.sent && a.status == Some(200) && a.result == Some(json!({"ok": true})) && !a.later && a.error.is_none(), "answered: {a:?}");
    let a = answer("answers_like", "conflict", Some("c-1")).await;
    assert!(a.sent && a.status == Some(409) && a.result.is_none() && !a.later, "a 409, for the caller to class: {a:?}");
    let a = answer("answers_like", "down", Some("d-1")).await;
    assert!(a.sent && a.status == Some(502) && a.later, "a 5xx: sent, later: {a:?}");
    let a = answer("answers_like", "slow", None).await;
    assert!(a.sent && a.status.is_none() && a.later, "a timeout: it left, nobody knows: {a:?}");
    let a = answer("answers_like", "garbled", None).await;
    assert!(a.sent && a.status == Some(200) && a.result.is_none() && a.error.is_some(), "a 2xx not read as described: {a:?}");
    let a = answer("guarded_like", "ok", None).await;
    assert!(!a.sent && a.status.is_none() && a.error.is_some(), "the guard refused it before it left: {a:?}");
    let a = connections::call_answer(k, admin, Some("other"), &call("answers_like", "ok", json!({}), None)).await.unwrap();
    assert!(!a.sent && a.error.is_some(), "a caller the connection does not list: {a:?}");
    // ── exists_if_answers_exists_and_call_still_refuses (S1-P0a-2): a duplicate answered with Hyperswitch's code ──
    let ops = json!({
        "open": {"path": "/dup400", "method": "POST", "body": "{}", "exists_if": "has(answer.error) && answer.error.code == 'HE_01'"},
        "refund": {"path": "/dup422", "method": "POST", "body": "{}", "exists_if": "has(answer.error) && answer.error.code == 'HE_01'"},
        "refuse": {"path": "/refuse", "method": "POST", "body": "{}", "exists_if": "has(answer.error) && has(answer.error.code) && answer.error.code == 'HE_01'"}});
    save("dup_like", json!({"base": base, "apps": ["depot"], "operations": ops})).await;
    for (op, status) in [("open", 400), ("refund", 422)] {
        let a = answer("dup_like", op, Some("dup-1")).await;
        assert!(a.exists && a.sent && a.status == Some(status) && a.result.is_none() && !a.later, "{op}: exists, to read back: {a:?}");
        let e = connections::call(k, app, Some("depot"), &call("dup_like", op, json!({}), Some("dup-2"))).await.unwrap_err();
        assert!(matches!(e, Error::Invalid(_)), "{op}: call still refuses: {e}");
    }
    let a = answer("dup_like", "refuse", Some("dup-3")).await;
    assert!(!a.exists && a.status == Some(422), "another refusal is not one: {a:?}");
    let bad = input("dup_bad", json!({"base": base, "operations": {"x": {"path": "/ok", "exists_if": "answer.error.code =="}}}), None);
    assert!(k.save_connection_def(admin, None, &bad).await.is_err(), "an expression that does not compile is refused");

    // ── call_is_unchanged ──
    assert_eq!(connections::call(k, app, Some("depot"), &call("answers_like", "ok", json!({}), None)).await.unwrap(), json!({"ok": true}));
    assert!(matches!(
        connections::call(k, app, Some("depot"), &call("answers_like", "down", json!({}), Some("d-2"))).await.unwrap_err(),
        Error::Unavailable(_)
    ));

    // ── a_held_connection_cannot_be_deleted_but_can_be_turned_off ──
    let mut tx = k.db.tenant_tx(admin.tenant).await.unwrap();
    connections::hold(&mut tx, admin.tenant, pay, "payments", "a payment account names it").await.unwrap();
    tx.commit().await.unwrap();
    let e = k.delete_connection_def(admin, pay).await.unwrap_err();
    assert!(matches!(e, Error::Conflict(_)) && e.to_string().contains("payments") && e.to_string().contains("a payment account names it"), "{e}");
    let mut off = input("pay_like", pay_desc, None);
    off.enabled = false;
    k.save_connection_def(app, Some(pay), &off).await.expect("turned off");
    let mut tx = k.db.tenant_tx(admin.tenant).await.unwrap();
    connections::release(&mut tx, admin.tenant, pay, "payments", "a payment account names it").await.unwrap();
    tx.commit().await.unwrap();
    k.delete_connection_def(app, pay).await.expect("released, it goes");
}

/// Being called: verified, recorded once, processed once, onto records or by the app.
async fn being_called(k: &Kernel, admin: &Ctx) {
    let tenant = admin.tenant;
    let (alert, parcel) = (admin.schema.entity("Alert").unwrap().table.clone(), admin.schema.entity("Parcel").unwrap().table.clone());
    let alerts = json!({"test": true, "inbound": {
        "verify": {"type": "signature", "header": "x-signature", "secret": "hook", "timestamp_header": "x-timestamp", "prefix": "sha256="},
        "delivery_header": "x-delivery",
        "map": {"entity": "Alert", "items_at": "/alerts", "by": {"external_id": "item.id"}, "set": {"title": "item.summary", "state": "item.state"}}}});
    let id = k.save_connection_def(admin, None, &input("monitor", alerts, Some(json!({"hook": INBOUND})))).await.unwrap();
    let now = chrono::Utc::now().timestamp();
    let post = |delivery: &str, ts: i64, body: &str, secret: &str| {
        let h = headers(&[("X-Signature", sign(secret, ts, body)), ("X-Timestamp", ts.to_string()), ("X-Delivery", delivery.to_string())]);
        let body = body.to_string();
        async move { k.connection_inbound(id, &h, &BTreeMap::new(), body.as_bytes()).await }
    };
    let one = r#"{"alerts": [{"id": "A-1", "summary": "Disk full", "state": "firing"}, {"id": "A-2", "summary": "CPU hot", "state": "firing"}]}"#;
    assert_eq!(post("d-1", now, one, INBOUND).await.unwrap(), json!({"accepted": true}));
    drain(k).await;
    assert_eq!(count(k, tenant, &format!("select count(*) from {alert} where tenant_id = $1 and state = 'firing'")).await, 2, "an alert per item, no app code");
    let resolved = r#"{"alerts": [{"id": "A-1", "summary": "Disk full", "state": "resolved"}]}"#;
    post("d-2", now, resolved, INBOUND).await.unwrap();
    drain(k).await;
    assert_eq!(count(k, tenant, &format!("select count(*) from {alert} where tenant_id = $1")).await, 2, "found by its key and changed, not made again");
    assert_eq!(count(k, tenant, &format!("select count(*) from {alert} where tenant_id = $1 and external_id = 'A-1' and state = 'resolved'")).await, 1);
    assert_eq!(
        count(k, tenant, "select count(*) from conn_inbound where tenant_id = $1 and state = 'done' and payload is null").await,
        2,
        "processed, its payload dropped"
    );

    // Every refusal is the same answer, and counted: a replay, a wrong signature, a stale one, an unsigned one, one too large, an unknown address.
    let alike = Error::Unauthorized("this call was not accepted".into()).to_string();
    let refusals = [
        post("d-1", now, one, INBOUND).await.unwrap_err(),
        post("d-3", now, one, "whsec-wrong").await.unwrap_err(),
        post("d-4", now - 3600, one, INBOUND).await.unwrap_err(),
        k.connection_inbound(id, &headers(&[("X-Delivery", "d-5".into())]), &BTreeMap::new(), one.as_bytes()).await.unwrap_err(),
        post("d-6", now, &json!({"alerts": [], "pad": "x".repeat(300 << 10)}).to_string(), INBOUND).await.unwrap_err(),
    ];
    assert!(refusals.iter().all(|e| e.to_string() == alike), "{refusals:?}");
    let unknown_before = ferrum_kernel::connections::inbound::refused_unknown();
    assert_eq!(k.connection_inbound(Uuid::now_v7(), &BTreeMap::new(), &BTreeMap::new(), b"{}").await.unwrap_err().to_string(), alike);
    assert_eq!(ferrum_kernel::connections::inbound::refused_unknown(), unknown_before + 1);
    let refused = k.connection_defs(admin).await.unwrap().into_iter().find(|c| c["name"] == "monitor").unwrap()["refused"].clone();
    assert_eq!(refused, json!(5));
    // Without a delivery id, what was signed stands for it: the same call again is a replay.
    let h = headers(&[("X-Signature", sign(INBOUND, now, one)), ("X-Timestamp", now.to_string())]);
    k.connection_inbound(id, &h, &BTreeMap::new(), one.as_bytes()).await.unwrap();
    assert_eq!(k.connection_inbound(id, &h, &BTreeMap::new(), one.as_bytes()).await.unwrap_err().to_string(), alike);
    // A payload the mapping cannot take is marked failed, saying why, and not tried again.
    let blank = r#"{"alerts": [{"id": "A-9", "state": "firing"}]}"#;
    post("d-7", now, blank, INBOUND).await.unwrap();
    drain(k).await;
    let failed = k.connection_inbound_log(admin, id, 10).await.unwrap().into_iter().find(|r| r["delivery"] == "d-7").unwrap();
    assert!(failed["state"] == "failed" && failed["error"].as_str().unwrap().contains("item 1"), "{failed}");

    // A form, a shared token, and the app that registered for the connection.
    let shop = json!({"test": true, "apps": ["depot"], "inbound": {"verify": {"type": "token", "header": "x-token", "secret": "token"}, "delivery_at": "/order", "handler": "depot"}});
    let shop = k.save_connection_def(admin, None, &input("shop", shop, Some(json!({"token": TOKEN})))).await.unwrap();
    let form = headers(&[("X-Token", TOKEN.into()), ("Content-Type", "application/x-www-form-urlencoded".into())]);
    k.connection_inbound(shop, &form, &BTreeMap::new(), b"order=O-1&ref=web").await.unwrap();
    assert_eq!(k.connection_inbound(shop, &form, &BTreeMap::new(), b"order=O-1&ref=web").await.unwrap_err().to_string(), alike, "the same order again");
    let wrong = headers(&[("X-Token", "tok-Qq19-shared-inbounD".into())]);
    assert_eq!(k.connection_inbound(shop, &wrong, &BTreeMap::new(), b"{}").await.unwrap_err().to_string(), alike);
    drain(k).await;
    assert_eq!(count(k, tenant, &format!("select count(*) from {parcel} where tenant_id = $1 and label = 'shop:web'")).await, 1, "handed to the app, once");
    let other_app =
        json!({"test": true, "apps": ["depot"], "inbound": {"verify": {"type": "token", "header": "x-token", "secret": "token"}, "handler": "crm"}});
    let e = k.save_connection_def(admin, None, &input("crm", other_app, None)).await.unwrap_err();
    assert!(e.to_string().contains("not one of the apps"), "{e}");

    // Signed without a timestamp (BD-49): the delivery id and the body are each taken once; refusals alike.
    let verify = json!({"type": "signature", "header": "x-carrier-sig", "secret": "hook", "encoding": "base64"});
    let map = json!({"entity": "Alert", "by": {"external_id": "/id"}, "set": {"title": "/status"}});
    let none = json!({"test": true, "inbound": {"verify": verify, "map": map}});
    let e = k.save_connection_def(admin, None, &input("tracking", none, None)).await.unwrap_err();
    assert!(e.to_string().contains("delivery id"), "neither a timestamp nor a delivery id: {e}");
    let d = json!({"test": true, "inbound": {"verify": verify, "delivery_header": "x-event-id", "map": map}});
    let tracking = k.save_connection_def(admin, None, &input("tracking", d, Some(json!({"hook": INBOUND})))).await.unwrap();
    let send = |event: &str, body: &str, secret: &str| {
        use base64::Engine as _;
        use hmac::Mac;
        let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body.as_bytes());
        let h = headers(&[("X-Carrier-Sig", base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes())), ("X-Event-Id", event.to_string())]);
        let body = body.to_string();
        async move { k.connection_inbound(tracking, &h, &BTreeMap::new(), body.as_bytes()).await }
    };
    let first = r#"{"id": "TRK-1", "status": "in transit"}"#;
    send("e-1", first, INBOUND).await.unwrap();
    let refusals = [
        send("e-2", first, INBOUND).await.unwrap_err(),
        send("e-1", r#"{"id": "TRK-1", "status": "delivered"}"#, INBOUND).await.unwrap_err(),
        send("e-3", r#"{"id": "TRK-1", "status": "delivered"}"#, "whsec-wrong").await.unwrap_err(),
    ];
    assert!(refusals.iter().all(|e| e.to_string() == alike), "the same body under a new id, an id again, a wrong signature: {refusals:?}");
    send("e-4", r#"{"id": "TRK-1", "status": "delivered"}"#, INBOUND).await.unwrap();
    drain(k).await;
    assert_eq!(count(k, tenant, &format!("select count(*) from {alert} where tenant_id = $1 and external_id = 'TRK-1' and title = 'delivered'")).await, 1);
    let refused = k.connection_defs(admin).await.unwrap().into_iter().find(|c| c["name"] == "tracking").unwrap()["refused"].clone();
    assert_eq!(refused, json!(3));
}

/// Pulling: a cursor kept between runs, pages bounded per run, each item mapped as an inbound call is.
async fn pulling(k: &Kernel, admin: &Ctx, base: &str, seen: &Seen) {
    let tenant = admin.tenant;
    let alert = admin.schema.entity("Alert").unwrap().table.clone();
    let map = json!({"entity": "Alert", "by": {"external_id": "item.id"}, "set": {"title": "item.title", "state": "'pulled'"}});
    let d = json!({"base": base, "operations": {"orders": {"path": "/orders", "query": {"cursor": "{{ cursor or '' }}"}}, "since": {"path": "/since", "query": {"since": "{{ inputs.cursor }}"}}},
        "pulls": [{"name": "orders", "operation": "orders", "every_minutes": 15, "items_at": "/data", "next_at": "/next", "max_pages": 1, "map": map},
                  {"name": "recent", "operation": "since", "every_minutes": 60, "items_at": "/data", "cursor": "time", "map": map}]});
    let id = k.save_connection_def(admin, None, &input("orders", d.clone(), None)).await.unwrap();
    let pulled = |n: i64| {
        let sql = format!("select count(*) from {alert} where tenant_id = $1 and state = 'pulled'");
        async move { assert_eq!(count(k, tenant, &sql).await, n) }
    };
    assert_eq!(k.sweep_pulls_at(chrono::Utc::now()).await.unwrap(), 2, "both due at once when new");
    assert_eq!(k.sweep_pulls_at(chrono::Utc::now()).await.unwrap(), 0, "and not queued twice");
    drain(k).await;
    pulled(3).await; // orders' first page (one page a run) and recent's one item
    let pulls = k.connection_pulls(admin, id).await.unwrap();
    let orders = pulls.iter().find(|p| p["name"] == "orders").unwrap();
    assert_eq!(orders["cursor"], "c2", "the token its answer gave, kept for the next run");
    let recent = pulls.iter().find(|p| p["name"] == "recent").unwrap();
    assert!(chrono::DateTime::parse_from_rfc3339(recent["cursor"].as_str().unwrap()).is_ok(), "the moment the run began: {recent}");
    k.pull_now(admin, id, "orders").await.unwrap();
    drain(k).await;
    pulled(4).await;
    assert!(seen.lock().unwrap().iter().any(|s| s.starts_with("GET /v1/orders?cursor=c2 ")));
    let since = recent["cursor"].as_str().unwrap().to_string();
    k.pull_now(admin, id, "recent").await.unwrap();
    drain(k).await;
    let asked = seen.lock().unwrap().iter().rev().find(|s| s.starts_with("GET /v1/since")).cloned().unwrap();
    assert!(asked.contains(&since.replace(':', "%3A").replace('+', "%2B")), "the last run's start is the next one's since: {asked}");
    pulled(4).await; // S-1 again: changed, not made twice
    // A pull reads: one that changes something is refused.
    let mut bad = d.clone();
    bad["operations"]["orders"]["method"] = json!("POST");
    assert!(k.save_connection_def(admin, Some(id), &input("orders", bad, None)).await.unwrap_err().to_string().contains("a pull only reads"));

    // A pull answered "later" is tried again from where it stood, before the next run, without a second job.
    let ops = json!({"shaky": {"path": "/shaky"}, "down": {"path": "/down"}, "broken": {"path": "/broken"}});
    let pull = |name: &str| json!({"name": name, "operation": name, "every_minutes": 15, "items_at": "/data", "next_at": "/next", "max_pages": 1, "map": map});
    let feeds = json!({"base": base, "operations": ops, "pulls": [pull("shaky"), pull("down"), pull("broken")]});
    let feeds = k.save_connection_def(admin, None, &input("feeds", feeds, None)).await.unwrap();
    let state = |name: &'static str| async move { k.connection_pulls(admin, feeds).await.unwrap().into_iter().find(|p| p["name"] == name).unwrap() };
    let job_of = |name: &'static str| {
        let sql = format!(
            "select (attempts * 10 + case status when 'queued' then 1 when 'done' then 2 else 3 end)::bigint from job where tenant_id = $1 and dedupe_key = '{feeds}:{name}' order by created_at desc limit 1"
        );
        async move { count(k, tenant, &sql).await }
    };
    let told = |name: &str| {
        let sql = format!("select count(*) from notification where tenant_id = $1 and title = 'Pulling {name} from feeds failed'");
        async move { count(k, tenant, &sql).await }
    };
    assert_eq!(k.sweep_pulls_at(chrono::Utc::now()).await.unwrap(), 3);
    while k.run_jobs_once(4).await.unwrap() > 0 {}
    assert_eq!(job_of("shaky").await, 11, "one attempt, queued again with backoff");
    assert!(state("shaky").await["cursor"].is_null(), "the cursor did not move");
    assert_eq!(told("shaky").await, 0, "not told of a run still being tried");
    assert_eq!(k.sweep_pulls_at(chrono::Utc::now() + chrono::Duration::minutes(2)).await.unwrap(), 0, "the next run is not due, nor queued over the retry");
    drain(k).await;
    assert_eq!(job_of("shaky").await, 32, "done on the third attempt");
    let shaky = state("shaky").await;
    assert_eq!((shaky["cursor"].as_str(), shaky["last_error"].is_null()), (Some("s2"), true), "{shaky}");
    assert_eq!(SHAKY.load(Ordering::SeqCst), 3);
    // Always "later": a bounded number of attempts, then recorded and told once per streak.
    assert_eq!(job_of("down").await, 42, "four attempts, then the run ends");
    assert!(state("down").await["last_error"].is_string());
    assert_eq!(told("down").await, 1);
    // A permanent refusal: not tried again, recorded, told once over two failed runs.
    assert_eq!(job_of("broken").await, 12, "one attempt");
    assert!(state("broken").await["last_error"].as_str().is_some_and(|e| e.contains("422")));
    k.pull_now(admin, feeds, "broken").await.unwrap();
    k.pull_now(admin, feeds, "down").await.unwrap();
    drain(k).await;
    assert_eq!((told("broken").await, told("down").await), (1, 1), "once per streak");
    // A run that works ends the streak; the next failure tells again.
    *DOWN.lock().unwrap() = false;
    k.pull_now(admin, feeds, "down").await.unwrap();
    drain(k).await;
    assert!(state("down").await["last_error"].is_null());
    *DOWN.lock().unwrap() = true;
    k.pull_now(admin, feeds, "down").await.unwrap();
    drain(k).await;
    assert_eq!(told("down").await, 2, "a new streak");
}

/// Answers beyond a JSON body (BD-46): headers and links in a result, Retry-After for a queued call, a page asked at
/// the address its Link named (and never off the connection's hosts), pointers that read null, required values,
/// expressions with the connection's name.
async fn answers(k: &Kernel, admin: &Ctx, base: &str, seen: &Seen) {
    let tenant = admin.tenant;
    let alert = admin.schema.entity("Alert").unwrap().table.clone();
    let map = json!({"entity": "Alert", "by": {"external_id": {"at": "/id", "required": true}}, "set": {"title": "/title", "state": "'linked'"}});
    let page = |name: &str| json!({"name": name, "operation": name, "every_minutes": 15, "items_at": "/data", "next_at": {"link": "next"}, "map": map});
    let d = json!({"base": base, "operations": {
        "post": {"path": "/posts", "method": "POST", "body": "{}", "result": {
            "id": {"header": "x-post-id"}, "where": {"header": "Location"}, "total": {"expr": "answer.counts.likes + answer.counts.shares"},
            "via": {"expr": "connection.name + ':' + inputs.ref"}, "missing": "/nope"}},
        "post_strict": {"path": "/posts", "method": "POST", "body": "{}", "result": {"id": "/id", "must": {"at": "/nope", "required": true}}},
        "post_secret": {"path": "/posts", "method": "POST", "body": "{}", "result": {"k": {"expr": "secret.api_key"}}},
        "busy": {"path": "/busy", "method": "POST", "body": "{}"},
        "feed": {"path": "/feed"}, "astray": {"path": "/astray"}},
        "pulls": [page("feed"), page("astray")]});
    k.save_connection_def(admin, None, &input("social", d, Some(json!({"api_key": SECRET})))).await.unwrap();
    let r = connections::call(k, admin, None, &call("social", "post", json!({"ref": "R-1"}), Some("p-1"))).await.unwrap();
    assert_eq!(
        r,
        json!({"id": "P-77", "where": "/v1/posts/P-77", "total": 7, "via": "social:R-1", "missing": null}),
        "headers, sums and the connection's name"
    );
    let e = connections::call(k, admin, None, &call("social", "post_strict", json!({}), Some("p-2"))).await.unwrap_err();
    assert!(matches!(&e, Error::Invalid(m) if m.ends_with("the answer has no must")), "{e}");
    let e = connections::call(k, admin, None, &call("social", "post_secret", json!({}), Some("p-3"))).await.unwrap_err();
    assert!(!e.to_string().contains(SECRET), "an answer's expression does not read the secrets: {e}");

    // A 429 with Retry-After: the queued call comes back when the service said, not on the backoff.
    let busy = json!({"name": "x_busy", "label": "Busy", "effects": [{"type": "call", "connection": "social", "operation": "busy", "queue": true}]});
    let add: NewCustomization = serde_json::from_value(json!({"entity": "Parcel", "op": {"op": "add_action", "action": busy}})).unwrap();
    k.batch_customizations(admin, vec![add], false).await.map_err(|e| e.1).unwrap();
    let admin = &k.load_ctx(tenant, admin.user, None, "it".into()).await.unwrap();
    let parcel: Uuid = k.insert(admin, "Parcel", obj(json!({"label": "B-1"}))).await.unwrap()["id"].as_str().unwrap().parse().unwrap();
    k.run_action(admin, "Parcel", parcel, "x_busy", json!({})).await.unwrap();
    while k.run_jobs_once(4).await.unwrap() > 0 {}
    let waits = count(
        k,
        tenant,
        &format!(
            "select extract(epoch from run_at - now())::bigint from job where tenant_id = $1 and kind = '{}' and status = 'queued'",
            connections::CALL_KIND
        ),
    )
    .await;
    assert!((100..=120).contains(&waits), "asked again after the service's 120 s: {waits}");
    drain(k).await;
    assert_eq!(BUSY.load(Ordering::SeqCst), 2);

    // Paging by the Link header: the next page asked at the address it named; one naming another host is refused.
    let id: Uuid = k.connection_defs(admin).await.unwrap().iter().find(|c| c["name"] == "social").unwrap()["id"].as_str().unwrap().parse().unwrap();
    k.pull_now(admin, id, "feed").await.unwrap();
    drain(k).await;
    assert!(seen.lock().unwrap().iter().any(|s| s.starts_with("GET /v1/feed?page=2 ")), "the page the link named");
    assert_eq!(count(k, tenant, &format!("select count(*) from {alert} where tenant_id = $1 and state = 'linked' and external_id in ('L-1', 'L-2')")).await, 2);
    k.pull_now(admin, id, "astray").await.unwrap();
    drain(k).await;
    let astray = k.connection_pulls(admin, id).await.unwrap().into_iter().find(|p| p["name"] == "astray").unwrap();
    assert!(astray["last_error"].as_str().is_some_and(|e| e.contains("10.0.0.1 is not one of the hosts")), "{astray}");

    // A mapping's pointer reads null where the key is not there; `required` fails the item, saying which.
    let hook = json!({"test": true, "inbound": {"verify": {"type": "token", "header": "x-token", "secret": "token"}, "map": {"entity": "Alert", "items_at": "/items",
        "by": {"external_id": {"at": "/id", "required": true}}, "set": {"state": "/state", "title": {"expr": "connection.name + ' ' + string(item.likes + item.shares)"}}}}});
    let hook = k.save_connection_def(admin, None, &input("posts_in", hook, Some(json!({"token": TOKEN})))).await.unwrap();
    let h = headers(&[("X-Token", TOKEN.into())]);
    k.connection_inbound(hook, &h, &BTreeMap::new(), json!({"items": [{"id": "N-1", "likes": 2, "shares": 5}]}).to_string().as_bytes()).await.unwrap();
    k.connection_inbound(
        hook,
        &h,
        &BTreeMap::new(),
        json!({"items": [{"id": "N-2", "likes": 1, "shares": 1}, {"likes": 0, "shares": 0}]}).to_string().as_bytes(),
    )
    .await
    .unwrap();
    drain(k).await;
    assert_eq!(
        count(k, tenant, &format!("select count(*) from {alert} where tenant_id = $1 and external_id = 'N-1' and title = 'posts_in 7' and state is null"))
            .await,
        1
    );
    let failed = k.connection_inbound_log(admin, hook, 10).await.unwrap().into_iter().find(|r| r["state"] == "failed").unwrap();
    assert!(failed["error"].as_str().unwrap().contains("item 2: external_id is required"), "{failed}");
    assert_eq!(
        count(k, tenant, &format!("select count(*) from {alert} where tenant_id = $1 and external_id = 'N-2'")).await,
        0,
        "the payload is taken whole or not at all"
    );
}

/// Bodies beyond JSON (BD-47): a multipart form with a stored file, a file as the whole body, the caller's right to
/// read it and the operation's limit; an answer stored as a file, fetched from the address it names within the
/// connection's hosts and limit, attached to the record the call is about.
async fn files(k: &Kernel, admin: &Ctx, base: &str, seen: &Seen) {
    let photo: Uuid = k.store_file(admin, None, "photo.png", "image/png", b"PNG-PHOTO").await.unwrap()["id"].as_str().unwrap().parse().unwrap();
    let big: Uuid = k.store_file(admin, None, "big.png", "image/png", &[b'x'; 2000]).await.unwrap()["id"].as_str().unwrap().parse().unwrap();
    let part = json!({"file": "{{ inputs.photo }}", "max_bytes": 1000});
    let d = json!({"base": base, "roles": ["Poster"], "operations": {
        "upload": {"path": "/media", "form": {"caption": "{{ inputs.caption }}", "media": part}, "result": {"kind": "/kind"}},
        "put_raw": {"path": "/media", "method": "PUT", "body": {"file": "{{ inputs.photo }}"}, "result": {"kind": "/kind", "len": "/len"}},
        "label": {"path": "/label", "method": "POST", "body": "{}", "result": {"tracking": "/tracking",
            "label": {"file": {"from": "/url", "name": "label-{{ inputs.ref }}.pdf", "max_bytes": 1000}}}},
        "label_astray": {"path": "/label-astray", "method": "POST", "body": "{}", "result": {"label": {"file": {"from": "/url"}}}},
        "label_big": {"path": "/label-big", "method": "POST", "body": "{}", "result": {"label": {"file": {"from": "/url", "max_bytes": 1000}}}},
        "raw": {"path": "/raw", "result": {"image": {"file": {"max_bytes": 100}}}}}});
    k.save_connection_def(admin, None, &input("media", d, None)).await.unwrap();
    let r = connections::call(k, admin, None, &call("media", "upload", json!({"caption": "Hello", "photo": photo}), Some("u-1"))).await.unwrap();
    assert!(r["kind"].as_str().unwrap().starts_with("multipart/form-data; boundary="), "{r}");
    let sent = seen.lock().unwrap().last().cloned().unwrap();
    assert!(sent.contains("Content-Disposition: form-data; name=\"caption\"\r\n\r\nHello\r\n"), "{sent}");
    assert!(sent.contains("name=\"media\"; filename=\"photo.png\"\r\nContent-Type: image/png\r\n\r\nPNG-PHOTO\r\n"), "{sent}");
    let r = connections::call(k, admin, None, &call("media", "put_raw", json!({"photo": photo}), Some("u-2"))).await.unwrap();
    assert_eq!(r, json!({"kind": "image/png", "len": 9}), "the file is the body, with its type");
    // Over the operation's limit, or a file the caller may not read: refused before anything is sent.
    let before = seen.lock().unwrap().len();
    let e = connections::call(k, admin, None, &call("media", "upload", json!({"caption": "x", "photo": big}), Some("u-3"))).await.unwrap_err();
    assert!(e.to_string().contains("larger than the 1000 bytes"), "{e}");
    let mut poster = admin.clone();
    (poster.is_admin, poster.roles) = (false, vec!["Poster".into()]);
    poster.user = k.create_user(admin, "poster@depot.test", "Poster", None, &[], false).await.unwrap();
    let e = connections::call(k, &poster, None, &call("media", "put_raw", json!({"photo": photo}), Some("u-4"))).await.unwrap_err();
    assert!(e.to_string().contains("is not one you may send"), "another's upload: {e}");
    assert_eq!(seen.lock().unwrap().len(), before, "nothing was sent");

    // A label at the address the answer names: fetched, stored, attached to the record the call is about.
    let parcel: Uuid = k.insert(admin, "Parcel", obj(json!({"label": "L-9"}))).await.unwrap()["id"].as_str().unwrap().parse().unwrap();
    let about = Call { entity: Some("Parcel".into()), record: Some(parcel), ..call("media", "label", json!({"ref": "R9"}), Some("l-1")) };
    let r = connections::call(k, admin, None, &about).await.unwrap();
    assert_eq!(r["tracking"], "T-1");
    let label: Uuid = r["label"].as_str().unwrap().parse().unwrap();
    assert_eq!(k.read_file(admin, label).await.unwrap(), ("label-R9.pdf".into(), "application/pdf".into(), b"%PDF-1.4 label".to_vec()));
    let attached = count(
        k,
        admin.tenant,
        &format!("select count(*) from file_object where tenant_id = $1 and id = '{label}' and entity = 'Parcel' and record_id = '{parcel}'"),
    )
    .await;
    assert_eq!(attached, 1, "attached to the parcel");
    assert!(seen.lock().unwrap().iter().rev().find(|s| s.starts_with("GET /v1/files/label.pdf")).is_some_and(|s| !s.contains("authorization")));
    let e = connections::call(k, admin, None, &call("media", "label_astray", json!({}), Some("l-2"))).await.unwrap_err();
    assert!(e.to_string().contains("10.0.0.1 is not one of the hosts"), "an address off the connection's hosts: {e}");
    let e = connections::call(k, admin, None, &call("media", "label_big", json!({}), Some("l-3"))).await.unwrap_err();
    assert!(e.to_string().contains("larger than 1000 bytes"), "{e}");
    // The answer itself, stored.
    let r = connections::call(k, admin, None, &call("media", "raw", json!({}), None)).await.unwrap();
    let image: Uuid = r["image"].as_str().unwrap().parse().unwrap();
    assert_eq!(k.read_file(admin, image).await.unwrap().1, "image/png");
}

/// Sign-in that is not the authorisation-code flow (BD-48): a session from an app password, refreshed by its own
/// operation, refused once and not hammered, reconnected; and a provider that registers its client and binds tokens
/// to the connection's key (DPoP), with nonces at the token address and at the service.
async fn sessions(k: &Kernel, admin: &Ctx, base: &str, seen: &Seen) -> Vec<String> {
    let tenant = admin.tenant;
    let login = json!({"path": "/session/login", "method": "POST", "changes": false,
        "body": "{\"identifier\": {{ secret.handle | json }}, \"password\": {{ secret.app_password | json }}}"});
    let refresh = json!({"path": "/session/refresh", "method": "POST", "body": "{}", "changes": false, "headers": {"authorization": "Bearer {{ inputs.refresh_token }}"}});
    let d = json!({"base": base, "auth": {"type": "session", "login": "login", "refresh": "refresh", "token_at": "/accessJwt", "refresh_at": "/refreshJwt", "expires_at": "/expiresIn"},
        "operations": {"login": login, "refresh": refresh, "me": {"path": "/session/me"}}});
    let secrets = json!({"handle": "acme.social", "app_password": APP_PASSWORD});
    let id = k.save_connection_def(admin, None, &input("network", d.clone(), Some(secrets.clone()))).await.unwrap();
    let me = || call("network", "me", json!({}), None);
    let logins = || SESSION.lock().unwrap().0;
    assert_eq!(connections::call(k, admin, None, &me()).await.unwrap(), json!({"handle": "acme-net"}), "signed in on first use");
    connections::call(k, admin, None, &me()).await.unwrap();
    assert_eq!(logins(), 1, "once");
    assert_eq!(k.connection_defs(admin).await.unwrap().iter().find(|c| c["name"] == "network").unwrap()["account"]["status"], "connected");
    // The login is never an operation anyone calls: its answer is a token.
    for e in [
        connections::call(k, admin, None, &call("network", "login", json!({}), None)).await.unwrap_err(),
        k.try_connection(admin, id, "refresh", &json!({}), None).await.unwrap_err(),
    ] {
        assert!(e.to_string().contains("signs in"), "{e}");
    }
    let mut pulled = d.clone();
    pulled["pulls"] = json!([{"name": "p", "operation": "login", "every_minutes": 15, "items_at": "/x", "cursor": "time", "map": {"entity": "Alert", "by": {"external_id": "/id"}}}]);
    assert!(k.save_connection_def(admin, Some(id), &input("network", pulled, None)).await.unwrap_err().to_string().contains("signs in"));
    // Expiring: its refresh operation; a 401: refreshed once and called again.
    let expire = || async move {
        let mut tx = k.db.tenant_tx(tenant).await.unwrap();
        sqlx::query("update conn_token set expires_at = now() - interval '1 minute' where tenant_id = $1 and conn_id = $2")
            .bind(tenant)
            .bind(id)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    };
    expire().await;
    connections::call(k, admin, None, &me()).await.unwrap();
    assert!(seen.lock().unwrap().iter().any(|r| r.starts_with("POST /v1/session/refresh")), "refreshed by its operation");
    SESSION.lock().unwrap().1 = "taken-back".into();
    let before = seen.lock().unwrap().iter().filter(|r| r.starts_with("POST /v1/session/refresh")).count();
    connections::call(k, admin, None, &me()).await.unwrap();
    assert_eq!(seen.lock().unwrap().iter().filter(|r| r.starts_with("POST /v1/session/refresh")).count(), before + 1);
    assert_eq!(logins(), 1);
    // A refresh refused: "needs reconnecting", the administrators told once, nothing tried again on each call.
    SESSION.lock().unwrap().2 = true;
    expire().await;
    let told = "select count(*) from notification where tenant_id = $1 and title = 'Reconnect network'";
    for _ in 0..2 {
        assert!(connections::call(k, admin, None, &me()).await.unwrap_err().to_string().contains("needs reconnecting"));
        assert_eq!(count(k, tenant, told).await, 1);
    }
    assert_eq!(logins(), 1);
    // Reconnected by an administrator: signed in afresh.
    SESSION.lock().unwrap().2 = false;
    assert_eq!(k.connect_session(admin, id).await.unwrap()["status"], "connected");
    connections::call(k, admin, None, &me()).await.unwrap();
    assert_eq!(logins(), 2);
    // A wrong password: refused once, then not tried on every call.
    let mut wrong = secrets.clone();
    wrong["app_password"] = json!("not-the-password");
    k.save_connection_def(admin, Some(id), &input("network", d.clone(), Some(wrong))).await.unwrap();
    for _ in 0..2 {
        assert!(connections::call(k, admin, None, &me()).await.unwrap_err().to_string().contains("needs reconnecting"));
    }
    assert_eq!(logins(), 3, "one login with the wrong password, not one a call");
    k.save_connection_def(admin, Some(id), &input("network", d, Some(secrets))).await.unwrap();
    connections::call(k, admin, None, &me()).await.unwrap();

    // A provider that registers its client and binds its tokens (DPoP).
    let provider = json!({"authorize_url": "https://id.example.test/authorize", "token_url": format!("{base}/dpop/token"),
        "registration_url": format!("{base}/dpop/register"), "dpop": true, "scopes": ["atproto"]});
    let d = json!({"base": base, "auth": {"type": "oauth", "provider": provider}, "operations": {"me": {"path": "/dpop/me"}}});
    let bound = k.save_connection_def(admin, None, &input("bound", d, None)).await.unwrap();
    let session = Uuid::now_v7();
    let url = k.connect_start(admin, bound, session).await.unwrap();
    assert_eq!(query(&url)["client_id"], "dyn-1", "the registered client");
    let registered = seen.lock().unwrap().iter().rev().find(|r| r.starts_with("POST /v1/dpop/register")).cloned().unwrap();
    let asked: Value = serde_json::from_str(registered.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(
        (asked["redirect_uris"].clone(), asked["dpop_bound_access_tokens"].clone()),
        (json!(["https://ferrum.example.test/api/connections/callback"]), json!(true))
    );
    let state = query(&k.connect_start(admin, bound, session).await.unwrap())["state"].clone();
    assert_eq!(BOUND.lock().unwrap().0, 1, "registered once");
    k.connect_finish(admin, session, &state, Some("CODE-1"), None).await.unwrap();
    assert_eq!(seen.lock().unwrap().iter().filter(|r| r.starts_with("POST /v1/dpop/token")).count(), 2, "asked again with the nonce");
    assert_eq!(
        connections::call(k, admin, None, &call("bound", "me", json!({}), None)).await.unwrap(),
        json!({"bound": true}),
        "a proof bound to the same key"
    );
    let listed = k.connection_defs(admin).await.unwrap().into_iter().find(|c| c["name"] == "bound").unwrap();
    assert_eq!(listed["secrets"], json!([]), "what the platform keeps is not listed: {listed}");
    // Moved elsewhere with a secret given: the client registered for the old hosts is not carried there.
    let moved = json!({"base": base, "allowed_hosts": ["elsewhere.example.test"], "auth": {"type": "oauth", "provider": provider},
        "operations": {"me": {"path": "/dpop/me"}}});
    k.save_connection_def(admin, Some(bound), &input("bound", moved.clone(), Some(json!({"note": "given"})))).await.unwrap();
    k.connect_start(admin, bound, Uuid::now_v7()).await.unwrap();
    assert_eq!(BOUND.lock().unwrap().0, 2, "registered again for the new hosts");
    // ── a_secret_follows_no_token_address_to_another_host (conn-secrets-provider-hosts) ──
    // Only the token address moves, no secret given: the client registered for the old one is not sent there; it
    // registers again.
    let mut away = moved.clone();
    away["auth"]["provider"]["token_url"] = json!("https://tokens.elsewhere.example.test/token");
    k.save_connection_def(admin, Some(bound), &input("bound", away.clone(), None)).await.unwrap();
    k.connect_start(admin, bound, Uuid::now_v7()).await.unwrap();
    assert_eq!(BOUND.lock().unwrap().0, 3, "the registered client stayed with the host it was given for");
    // The same for a revocation address.
    away["auth"]["provider"]["revoke_url"] = json!("https://revoke.elsewhere.example.test/revoke");
    k.save_connection_def(admin, Some(bound), &input("bound", away, None)).await.unwrap();
    k.connect_start(admin, bound, Uuid::now_v7()).await.unwrap();
    assert_eq!(BOUND.lock().unwrap().0, 4, "nor followed the revocation address");
    vec![APP_PASSWORD.into(), SESSION_REFRESH.into(), "Ww3-access".into(), REGISTERED.into(), "DP-AT-Ww9".into()]
}

/// Operating a connection (BD-50): secrets merged without the rest, `meta` kept, a pull on a person's own connection
/// run as each person connected (their sign-in, their rights) and stopped when their sign-in needs reconnecting or
/// their account is closed, and what it maps marked as fetched from outside, so an automation for new records passes
/// it by.
async fn operating(k: &Kernel, admin: &Ctx, base: &str) {
    let tenant = admin.tenant;
    let carrier: Uuid = k.connection_defs(admin).await.unwrap().iter().find(|c| c["name"] == "carrier").unwrap()["id"].as_str().unwrap().parse().unwrap();
    let set = BTreeMap::from([("webhook".to_string(), "wh-Ee42-merged".to_string())]);
    assert_eq!(k.merge_connection_secrets(admin, carrier, &set, &[]).await.unwrap(), vec!["api_key".to_string(), "webhook".into()]);
    connections::call(k, admin, None, &call("carrier", "find", json!({}), None)).await.expect("the rest kept");
    assert_eq!(k.merge_connection_secrets(admin, carrier, &BTreeMap::new(), &["webhook".into()]).await.unwrap(), vec!["api_key".to_string()]);
    assert!(k.merge_connection_secrets(admin, carrier, &BTreeMap::from([("Bad Name".into(), "x".into())]), &[]).await.is_err());
    let mut clerk = admin.clone();
    clerk.is_admin = false;
    assert!(matches!(k.merge_connection_secrets(&clerk, carrier, &set, &[]).await.unwrap_err(), Error::Forbidden(_)));
    let audited = count(
        k,
        tenant,
        "select count(*) from audit_event where tenant_id = $1 and action = 'secrets' and diff::text like '%webhook%' and diff::text not like '%Ee42%'",
    )
    .await;
    assert_eq!(audited, 2, "audited by name only");
    // An address changed: the secrets kept for the old hosts are not re-kept for the new ones by a later merge.
    let at = |hosts: Value, path: &str| json!({"base": base, "allowed_hosts": hosts, "auth": {"type": "bearer", "secret": "api_key"}, "operations": {"find": {"path": path}, "other": {"path": "/ok"}}});
    let moved = k.save_connection_def(admin, None, &input("moved", at(json!([]), "/ok"), Some(json!({"api_key": SECRET})))).await.unwrap();
    connections::call(k, admin, None, &call("moved", "find", json!({}), None)).await.expect("given for its hosts");
    k.save_connection_def(admin, Some(moved), &input("moved", at(json!(["elsewhere.example.test"]), "/ok"), None)).await.unwrap();
    let merged = k.merge_connection_secrets(admin, moved, &set, &[]).await.unwrap();
    assert_eq!(merged, vec!["webhook".to_string()], "only what was given for the new hosts");
    let e = connections::call(k, admin, None, &call("moved", "find", json!({}), None)).await.unwrap_err();
    assert!(e.to_string().contains("has no secret api_key"), "asked for again: {e}");
    // Hosts unchanged: the secrets stay, and the save names each operation that changed by a digest of it.
    k.merge_connection_secrets(admin, moved, &BTreeMap::from([("api_key".to_string(), SECRET.to_string())]), &[]).await.unwrap();
    k.save_connection_def(admin, Some(moved), &input("moved", at(json!(["elsewhere.example.test"]), "/ok/changed"), None)).await.unwrap();
    connections::call(k, admin, None, &call("moved", "other", json!({}), None)).await.expect("kept");
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    let diff: Value = sqlx::query_scalar("select diff from audit_event where tenant_id = $1 and record_id = $2 and action = 'save' order by id desc limit 1")
        .bind(tenant)
        .bind(moved)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let ops = diff["operations"].as_object().unwrap_or_else(|| panic!("no operations in {diff}"));
    assert_eq!(ops.keys().collect::<Vec<_>>(), vec!["find"], "only the one changed: {diff}");
    assert!(ops["find"].as_str().is_some_and(|d| d.len() == 64 && d.chars().all(|c| c.is_ascii_hexdigit())), "{diff}");
    // `meta`: kept and given back, bounded.
    let d = json!({"test": true, "meta": {"caps": ["video", "threads"]}, "operations": {"a": {}}});
    k.save_connection_def(admin, None, &input("caps", d, None)).await.unwrap();
    let listed = k.connection_defs(admin).await.unwrap().into_iter().find(|c| c["name"] == "caps").unwrap();
    assert_eq!(listed["description"]["meta"], json!({"caps": ["video", "threads"]}));
    for meta in [json!("text"), json!({"pad": "x".repeat(20 << 10)})] {
        assert!(k.save_connection_def(admin, None, &input("caps2", json!({"test": true, "meta": meta}), None)).await.unwrap_err().to_string().contains("meta"));
    }

    // A person's own mailbox, pulled as them.
    automation::save(
        k,
        admin,
        &obj(json!({"name": "Greet", "entity": "Alert", "event": "created", "condition": "origin != 'outside'",
        "actions": [{"type": "set_fields", "values": {"state": "'greeted'"}}]})),
    )
    .await
    .unwrap();
    let ana_id = k.create_user(admin, "ana@depot.test", "Ana", None, &[], false).await.unwrap();
    k.set_user_roles(admin, ana_id, &["Mailer".into()]).await.unwrap();
    let ana = k.load_ctx(tenant, ana_id, None, "it".into()).await.unwrap();
    let provider = json!({"authorize_url": "https://id.example.test/authorize", "token_url": format!("{base}/oauth/token"), "client_id": "ferrum-test", "client_secret": "client"});
    let map = json!({"entity": "Alert", "by": {"external_id": "/id"}, "set": {"title": "/title"}, "outside": true});
    let d = json!({"base": base, "auth": {"type": "oauth", "owner": "person", "provider": provider}, "roles": ["Mailer"], "operations": {"mine": {"path": "/mine"}},
        "pulls": [{"name": "mail", "operation": "mine", "every_minutes": 15, "items_at": "/data", "cursor": "time", "map": map}]});
    let inbox = k.save_connection_def(admin, None, &input("inbox", d, Some(json!({"client": CLIENT})))).await.unwrap();
    assert!(k.connection_pulls(admin, inbox).await.unwrap().is_empty(), "nobody has connected: nothing to pull");
    PROVIDER.lock().unwrap().0 = false;
    let session = Uuid::now_v7();
    let state = query(&k.connect_start(&ana, inbox, session).await.unwrap())["state"].clone();
    k.connect_finish(&ana, session, &state, Some("CODE-1"), None).await.unwrap();
    let pulls = k.connection_pulls(admin, inbox).await.unwrap();
    assert_eq!(pulls.iter().map(|p| p["user"].clone()).collect::<Vec<_>>(), vec![json!(ana_id)], "one for her");
    k.pull_now(admin, inbox, "mail").await.unwrap();
    drain(k).await;
    let alert = admin.schema.entity("Alert").unwrap().table.clone();
    let made = count(k, tenant, &format!("select count(*) from {alert} where tenant_id = $1 and external_id = 'MAIL-1' and created_by = '{ana_id}'")).await;
    assert_eq!(made, 1, "made as her");
    while k.dispatch_outbox_once().await.unwrap_or(0) > 0 {}
    assert_eq!(
        count(k, tenant, &format!("select count(*) from {alert} where tenant_id = $1 and external_id = 'MAIL-1' and state is null")).await,
        1,
        "fetched from outside: not greeted"
    );
    let mine: Uuid = k.insert(admin, "Alert", obj(json!({"title": "Typed here"}))).await.unwrap()["id"].as_str().unwrap().parse().unwrap();
    while k.dispatch_outbox_once().await.unwrap_or(0) > 0 {}
    assert_eq!(k.get(admin, "Alert", mine, false).await.unwrap()["state"], "greeted", "one made here is");
    // Her sign-in needs reconnecting: the pull waits, telling nothing more; connected again, it runs.
    let failed = format!("select count(*) from notification where tenant_id = $1 and user_id = '{ana_id}' and title like 'Pulling%'");
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    sqlx::query("update conn_token set status = 'needs_reconnecting' where tenant_id = $1 and user_id = $2")
        .bind(tenant)
        .bind(ana_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    k.pull_now(admin, inbox, "mail").await.unwrap();
    drain(k).await;
    assert!(k.connection_pulls(admin, inbox).await.unwrap()[0]["next_run"].is_null(), "waiting for her");
    assert_eq!(count(k, tenant, &failed).await, 0);
    let state = query(&k.connect_start(&ana, inbox, session).await.unwrap())["state"].clone();
    k.connect_finish(&ana, session, &state, Some("CODE-1"), None).await.unwrap();
    assert!(!k.connection_pulls(admin, inbox).await.unwrap()[0]["next_run"].is_null(), "running again");
    // Her account closed: her pulls go.
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    sqlx::query("update app_user set is_active = false where tenant_id = $1 and id = $2").bind(tenant).bind(ana_id).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    k.pull_now(admin, inbox, "mail").await.unwrap();
    drain(k).await;
    assert!(k.connection_pulls(admin, inbox).await.unwrap().is_empty(), "stopped");
}

fn query(url: &str) -> BTreeMap<String, String> {
    reqwest::Url::parse(url).unwrap().query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect()
}

/// A person authorises an account: PKCE, state bound to them and their session, used once; tokens sealed, refreshed
/// ahead and when a service refuses one; a revoked sign-in marks the connection and tells its owner once; disconnecting
/// revokes. What must never be kept: the states and verifiers it made.
async fn signing_in(k: &Kernel, admin: &Ctx, base: &str, seen: &Seen) -> Vec<String> {
    let tenant = admin.tenant;
    let person = |email: &'static str| async move {
        let id = k.create_user(admin, email, email, None, &[], false).await.unwrap();
        let mut c = k.load_ctx(tenant, id, None, "it".into()).await.unwrap();
        c.roles.push("Mailer".into());
        c
    };
    let (pia, bo) = (person("pia@depot.test").await, person("bo@depot.test").await);
    let provider = json!({"authorize_url": "https://id.example.test/authorize", "token_url": format!("{base}/oauth/token"), "revoke_url": format!("{base}/oauth/revoke"),
        "scopes": ["mail.read", "offline"], "client_id": "ferrum-test", "client_secret": "client", "account_at": "/id_token/email"});
    let d =
        json!({"base": base, "auth": {"type": "oauth", "owner": "person", "provider": provider}, "roles": ["Mailer"], "operations": {"me": {"path": "/me"}}});
    let id = k.save_connection_def(admin, None, &input("mailbox", d, Some(json!({"client": CLIENT})))).await.unwrap();
    let (s1, s2) = (Uuid::now_v7(), Uuid::now_v7());
    let me = || call("mailbox", "me", json!({}), None);
    let mut made = Vec::new();
    let start = |who: Ctx, session: Uuid| async move {
        let url = k.connect_start(&who, id, session).await.unwrap();
        let q = query(&url);
        (q["state"].clone(), q)
    };
    let (state, q) = start(pia.clone(), s1).await;
    assert_eq!(q["redirect_uri"], "https://ferrum.example.test/api/connections/callback", "the platform's own address, exactly");
    assert_eq!((q["code_challenge_method"].as_str(), q["scope"].as_str(), q["response_type"].as_str()), ("S256", "mail.read offline", "code"));
    made.push(state.clone());
    let refused = |r: ferrum_kernel::Result<Uuid>| matches!(r, Err(Error::Unauthorized(_)));
    assert!(refused(k.connect_finish(&pia, s1, "a-tampered-state", Some("CODE-1"), None).await), "a state it did not make");
    assert!(refused(k.connect_finish(&pia, s2, &state, Some("CODE-1"), None).await), "another browser session");
    assert!(refused(k.connect_finish(&pia, s1, &state, Some("CODE-1"), None).await), "a state is used once, even by a wrong try");
    let (state, _) = start(pia.clone(), s1).await;
    made.push(state.clone());
    assert!(refused(k.connect_finish(&bo, s1, &state, Some("CODE-1"), None).await), "another person");
    let (state, q) = start(pia.clone(), s1).await;
    made.push(state.clone());
    assert!(k.connect_finish(&pia, s1, &state, None, Some("access_denied<script>")).await.unwrap_err().to_string().ends_with("access_deniedscript"));
    let (state, q2) = start(pia.clone(), s1).await;
    made.push(state.clone());
    assert_eq!(k.connect_finish(&pia, s1, &state, Some("CODE-1"), None).await.unwrap(), id);
    let exchanged = seen.lock().unwrap().iter().rev().find(|s| s.starts_with("POST /v1/oauth/token")).cloned().unwrap();
    let form = query(&format!("http://f/?{}", exchanged.split("\r\n\r\n").nth(1).unwrap()));
    use base64::Engine as _;
    use sha2::Digest as _;
    let verifier = form["code_verifier"].clone();
    assert_eq!(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(verifier.as_bytes())), q2["code_challenge"], "PKCE S256");
    assert_ne!(q["code_challenge"], q2["code_challenge"]);
    assert_eq!((form["redirect_uri"].as_str(), form["client_secret"].as_str()), ("https://ferrum.example.test/api/connections/callback", CLIENT));
    made.push(verifier);
    let mine = k.personal_connections(&pia).await.unwrap();
    assert_eq!((mine[0]["status"].as_str(), mine[0]["account"].as_str()), (Some("connected"), Some("pia@mail.test")), "{mine:?}");

    // Calls go with the caller's own account; another person has none.
    assert_eq!(connections::call(k, &pia, None, &me()).await.unwrap(), json!({"email": "pia@mail.test"}));
    assert!(connections::call(k, &bo, None, &me()).await.unwrap_err().to_string().contains("not connected"));
    let expire = |at: &'static str| async move {
        let mut tx = k.db.tenant_tx(tenant).await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!("update conn_token set expires_at = now() + interval '{at}' where tenant_id = $1")))
            .bind(tenant)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    };
    // About to expire: refreshed before the call.
    expire("-1 minute").await;
    connections::call(k, &pia, None, &me()).await.unwrap();
    assert_eq!(PROVIDER.lock().unwrap().1, 2);
    // A service that refuses the token: refreshed once, the call made again.
    PROVIDER.lock().unwrap().2 = "taken-back".into();
    connections::call(k, &pia, None, &me()).await.unwrap();
    assert_eq!(PROVIDER.lock().unwrap().1, 3);
    // Two calls refused at once: refreshed once, and the other call takes what that gave (the provider takes only its
    // newest token). Each waits for the token's row in turn, held here until both do.
    PROVIDER.lock().unwrap().2 = "taken-back".into();
    let mut held = k.db.system_tx().await.unwrap();
    sqlx::query("select 1 from conn_token where tenant_id = $1 for update").bind(tenant).execute(&mut *held).await.unwrap();
    let release = async {
        for _ in 0..500 {
            let waiting: i64 = sqlx::query_scalar(
                "select count(*) from pg_stat_activity where datname = current_database() and wait_event_type = 'Lock' and query like '%conn_token%for update%'",
            )
            .fetch_one(&k.db.pool)
            .await
            .unwrap();
            if waiting == 2 {
                return held.rollback().await.unwrap();
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("the two calls never both waited for the token's row");
    };
    let both = me();
    let (first, second, ()) = tokio::join!(connections::call(k, &pia, None, &both), connections::call(k, &pia, None, &both), release);
    assert_eq!((first.unwrap(), second.unwrap()), (json!({"email": "pia@mail.test"}), json!({"email": "pia@mail.test"})));
    assert_eq!(PROVIDER.lock().unwrap().1, 4, "refreshed once");
    // Ahead of its expiry, by the job.
    expire("5 minutes").await;
    assert_eq!(k.sweep_tokens_at(chrono::Utc::now()).await.unwrap(), 1);
    drain(k).await;
    assert_eq!(PROVIDER.lock().unwrap().1, 5);

    // Revoked at the provider: "needs reconnecting", its owner told once.
    PROVIDER.lock().unwrap().0 = true;
    expire("-1 minute").await;
    let told = "select count(*) from notification where tenant_id = $1 and title = 'Reconnect mailbox'";
    for _ in 0..2 {
        assert!(connections::call(k, &pia, None, &me()).await.unwrap_err().to_string().contains("needs reconnecting"));
        assert_eq!(count(k, tenant, told).await, 1);
    }
    assert_eq!(k.personal_connections(&pia).await.unwrap()[0]["status"], "needs_reconnecting");
    // Connected again, then disconnected: revoked at the provider, gone here.
    PROVIDER.lock().unwrap().0 = false;
    let (state, _) = start(pia.clone(), s1).await;
    made.push(state.clone());
    k.connect_finish(&pia, s1, &state, Some("CODE-1"), None).await.unwrap();
    connections::call(k, &pia, None, &me()).await.unwrap();
    assert!(k.connect_remove(&pia, id).await.unwrap(), "the provider confirmed");
    let revoked = seen.lock().unwrap().iter().rev().find(|s| s.starts_with("POST /v1/oauth/revoke")).cloned().unwrap();
    assert!(revoked.contains(&format!("token={REFRESH}")) && revoked.contains("token_type_hint=refresh_token"));
    assert!(connections::call(k, &pia, None, &me()).await.unwrap_err().to_string().contains("not connected"));

    // The workspace's account is an administrator's to connect.
    let org = json!({"base": base, "auth": {"type": "oauth", "provider": {"authorize_url": "https://id.example.test/authorize", "token_url": format!("{base}/oauth/token"), "client_id": "ferrum-org"}},
                     "operations": {"me": {"path": "/me"}}});
    let org = k.save_connection_def(admin, None, &input("org", org, None)).await.unwrap();
    assert!(matches!(k.connect_start(&pia, org, s1).await.unwrap_err(), Error::Forbidden(_)));
    let url = k.connect_start(admin, org, s1).await.unwrap();
    made.push(query(&url)["state"].clone());
    let bad = json!({"auth": {"type": "oauth", "provider": {"authorize_url": "javascript:alert(1)", "token_url": "https://x.test/t", "client_id": "c"}}, "test": true});
    assert!(k.save_connection_def(admin, None, &input("bad", bad, None)).await.unwrap_err().to_string().contains("authorize_url"));
    made
}

/// A person's data (BD-35): their own sign-in, the calls they made, a call about a record of theirs, a capture and a
/// delivery naming them are in their report; erasure destroys the sign-in's tokens and revokes them at the provider
/// (recorded), and leaves the log's lines without what named them.
async fn erasing(k: &Kernel, admin: &Ctx, seen: &Seen, store: Arc<Memory>) {
    let tenant = admin.tenant;
    let ivy_id = k.create_user(admin, "ivy@depot.test", "Ivy", None, &[], false).await.unwrap();
    let mut ivy = k.load_ctx(tenant, ivy_id, None, "it".into()).await.unwrap();
    ivy.roles.push("Mailer".into());
    let defs = k.connection_defs(admin).await.unwrap();
    let id_of = |name: &str| -> Uuid { defs.iter().find(|c| c["name"] == name).unwrap()["id"].as_str().unwrap().parse().unwrap() };
    let (mailbox, carrier) = (id_of("mailbox"), id_of("carrier"));
    PROVIDER.lock().unwrap().0 = false;
    let session = Uuid::now_v7();
    let state = query(&k.connect_start(&ivy, mailbox, session).await.unwrap())["state"].clone();
    k.connect_finish(&ivy, session, &state, Some("CODE-1"), None).await.unwrap();
    connections::call(k, &ivy, None, &call("mailbox", "me", json!({}), None)).await.unwrap();
    let parcel: Uuid =
        k.insert(admin, "Parcel", obj(json!({"label": "ivy@depot.test", "tracking": "T-9"}))).await.unwrap()["id"].as_str().unwrap().parse().unwrap();
    let about = Call { entity: Some("Parcel".into()), record: Some(parcel), ..call("carrier", "find", json!({"q": "x"}), None) };
    connections::call(k, admin, None, &about).await.unwrap();
    connections::call(k, admin, None, &call("carrier", "find", json!({"q": "ivy@depot.test"}), None)).await.unwrap();
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    sqlx::query("insert into conn_inbound (tenant_id, conn_id, delivery, state, payload, error) values ($1, $2, 'd-ivy', 'failed', $3, 'no')")
        .bind(tenant)
        .bind(carrier)
        .bind(json!({"from": "Ivy@Depot.test"}))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let report = k.personal_data(admin, "ivy@depot.test").await.unwrap();
    let held: Vec<&Value> = report["apps"].as_array().unwrap().iter().filter(|a| a["app"] == "connections").map(|a| &a["held"]).collect();
    let kinds = |kind: &str| held.iter().filter(|h| h["kind"] == kind).count();
    assert_eq!((kinds("sign_in"), kinds("inbound")), (1, 1), "{report}");
    assert!(held.iter().any(|h| h["kind"] == "call" && h["made_by_them"] == json!(true)), "the call they made: {report}");
    assert!(held.iter().any(|h| h["record"] == json!(parcel)), "the call about their record: {report}");
    assert!(held.iter().any(|h| h["operation"] == "find" && h["record"].is_null()), "the capture naming them: {report}");
    assert!(!report.to_string().contains(REFRESH), "never a token");

    let revokes = || seen.lock().unwrap().iter().filter(|s| s.starts_with("POST /v1/oauth/revoke")).count();
    let before = revokes();
    let erased = k.erase_personal_data(admin, "ivy@depot.test", "asked to be forgotten").await.unwrap();
    assert_eq!(erased["sign_ins_revoked"], json!([{"connection": mailbox, "revoked": true}]), "{erased}");
    assert_eq!(revokes(), before + 1, "revoked at the provider");
    let left = |sql: &'static str| async move { count(k, tenant, sql).await };
    assert_eq!(
        left("select count(*) from conn_token where tenant_id = $1 and user_id <> '00000000-0000-0000-0000-000000000000'").await,
        0,
        "the tokens are gone"
    );
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    let hers: i64 =
        sqlx::query_scalar("select count(*) from conn_call where tenant_id = $1 and user_id = $2").bind(tenant).bind(ivy_id).fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(hers, 0, "no call names her as its caller");
    assert_eq!(left("select count(*) from conn_call where tenant_id = $1 and lower(concat(debug::text, error, result::text)) like '%ivy@depot%'").await, 0);
    assert_eq!(
        left(
            "select count(*) from conn_call where tenant_id = $1 and record_id is not null and debug is not null and entity = 'Parcel' and operation = 'find'"
        )
        .await,
        0
    );
    assert_eq!(left("select count(*) from conn_inbound where tenant_id = $1 and payload is null and delivery = 'd-ivy'").await, 1, "the line stays, emptied");
    assert_eq!(left("select count(*) from audit_event where tenant_id = $1 and action = 'revoke_on_erasure'").await, 1, "recorded");
    let again = k.personal_data(admin, "ivy@depot.test").await.unwrap();
    // The record stays theirs (only its declared fields go), so the call about it is still listed, emptied.
    let left: Vec<&Value> = again["apps"].as_array().unwrap().iter().filter(|a| a["app"] == "connections").map(|a| &a["held"]).collect();
    assert!(left.iter().all(|h| h["record"] == json!(parcel) && h["made_by_them"] == json!(false)), "{again}");

    // A restore from before the erasure brings her rows back; the erasure's journal takes them again.
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    sqlx::query("update app_user set email = 'ivy@depot.test' where tenant_id = $1 and id = $2").bind(tenant).bind(ivy_id).execute(&mut *tx).await.unwrap();
    sqlx::query("insert into conn_token (tenant_id, conn_id, user_id) values ($1, $2, $3)")
        .bind(tenant)
        .bind(mailbox)
        .bind(ivy_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("insert into conn_call (tenant_id, id, conn_id, operation, outcome, user_id, debug) values ($1, $2, $3, 'me', 'ok', $4, $5)")
        .bind(tenant)
        .bind(Uuid::now_v7())
        .bind(mailbox)
        .bind(ivy_id)
        .bind(json!({"request": {"url": "https://x.test/?to=ivy%40depot.test"}}))
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("update conn_inbound set payload = $3 where tenant_id = $1 and conn_id = $2 and delivery = 'd-ivy'")
        .bind(tenant)
        .bind(carrier)
        .bind(json!({"from": "ivy@depot.test"}))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let key = format!("{}{tenant}/1.json", ferrum_kernel::privacy::JOURNAL_PREFIX);
    let entry =
        json!({"tenant": tenant, "erasure": {"account": ivy_id, "records": [{"entity": "Parcel", "id": parcel, "fields": ["tracking"]}], "reason": "r"}});
    ferrum_kernel::files::FileStore::put(&*store, &key, entry.to_string().as_bytes()).await.unwrap();
    k.reapply_erasure(&key).await.unwrap();
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    let back: (i64, i64, i64) = sqlx::query_as(
        "select (select count(*) from conn_token where tenant_id = $1 and user_id = $2), (select count(*) from conn_call where tenant_id = $1 and user_id = $2), \
           (select count(*) from conn_inbound where tenant_id = $1 and payload is not null and delivery = 'd-ivy')",
    )
    .bind(tenant)
    .bind(ivy_id)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(back, (0, 0, 0), "the restored sign-in, call and delivery are taken again");
}

/// Stored files, in memory.
#[derive(Default)]
struct Memory(Mutex<BTreeMap<String, Vec<u8>>>);

#[async_trait]
impl ferrum_kernel::files::FileStore for Memory {
    async fn put(&self, key: &str, data: &[u8]) -> ferrum_kernel::Result<()> {
        self.0.lock().unwrap().insert(key.into(), data.to_vec());
        Ok(())
    }
    async fn get(&self, key: &str) -> ferrum_kernel::Result<Vec<u8>> {
        self.0.lock().unwrap().get(key).cloned().ok_or_else(|| Error::NotFound(key.into()))
    }
    async fn delete(&self, key: &str) -> ferrum_kernel::Result<()> {
        self.0.lock().unwrap().remove(key);
        Ok(())
    }
}

#[test]
fn connections_call_out_safely() {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
}

async fn boot() -> (Arc<Kernel>, Ctx) {
    let url = std::env::var("FERRUM_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_test".into());
    let db = Db::connect(DbConfig { url: url.clone(), max_connections: 12, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists public cascade; drop schema if exists vault cascade; create schema public;").execute(&db.pool).await.expect("reset");
    let opener = ferrum_kernel::vault::Opener {
        database_url: url.clone(),
        file: "/nonexistent/root.key".into(),
        kdf: ferrum_kernel::vault::Kdf { m_kib: 64, t: 1, p: 1 },
        ..Default::default()
    };
    ferrum_kernel::vault::open(&db, opener, false).await.expect("the vault");
    let core = ferrum_meta::catalog::load_package_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages/core")).expect("core");
    let files: BTreeMap<String, String> =
        [("package.yaml", PACKAGE), ("entities/parcel.yaml", ENTITIES)].into_iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let depot = ferrum_meta::catalog::load_package_files(&files).expect("package");
    let settings = KernelSettings { connection_hosts: vec!["127.0.0.1".into()], public_url: Some("https://ferrum.example.test".into()), ..Default::default() };
    let mut hooks = HookRegistry::default();
    hooks.add_inbound_handler("depot", Arc::new(Depot));
    hooks.add_inbound_responder("depot", Arc::new(Answering));
    let k = Kernel::boot(db, Catalog::from_packages(vec![core, depot]).unwrap(), hooks, settings, None).await.expect("boot");
    let tenant = k
        .create_tenant(NewTenant {
            slug: "depot".into(),
            name: "depot".into(),
            admin_email: "admin@depot.test".into(),
            admin_password: "Correct-Horse-9".into(),
            admin_name: None,
            packages: vec!["depot".into()],
            settings: None,
        })
        .await
        .unwrap();
    let session = k.login("depot", "admin@depot.test", "Correct-Horse-9").await.unwrap();
    let admin = k.load_ctx(tenant, session.user, None, "it".into()).await.unwrap();
    (k, admin)
}

async fn scenario() {
    let (k, admin) = boot().await;
    let store = Arc::new(Memory::default());
    k.set_file_store(store.clone());
    let seen: Seen = Arc::default();
    let port = service(seen.clone()).await;
    let base = format!("http://127.0.0.1:{port}/v1");
    let ops = json!({
        "create_label": {"path": "/labels", "body": "{\"weight\": {{ inputs.weight | json }}, \"ref\": {{ inputs.ref | json }}}",
                         "result": {"tracking": "/tracking", "cost": "/cost/amount"}, "idempotency_header": "Idempotency-Key", "inputs": ["weight", "ref"]},
        "echo": {"path": "/echo", "error_at": "/error/message"},
        "slow": {"path": "/slow"},
        "big": {"path": "/big"},
        "flaky": {"path": "/flaky", "method": "POST", "body": "{}", "error_at": "/error/message"},
        "refuse": {"path": "/refuse", "method": "POST", "body": "{}", "error_at": "/error/message"},
        "hop": {"path": "/hop"},
        "hop_private": {"path": "/hop-private"},
        "hop_localhost": {"path": "/hop-localhost"},
        "find": {"path": "/ok", "query": {"q": "{{ inputs.q }}"}},
        "lookup": {"path": "/ok/{{ inputs.id }}"}
    });
    let desc = json!({"base": base, "auth": {"type": "bearer", "secret": "api_key"}, "headers": {"x-account": "acme"}, "timeout_ms": 1000, "max_bytes": 1000,
                      "roles": ["Shipper"], "apps": ["depot"], "operations": ops});
    let carrier = k.save_connection_def(&admin, None, &input("carrier", desc.clone(), Some(json!({"api_key": SECRET})))).await.unwrap();
    k.debug_connection(&admin, carrier, 10).await.unwrap();
    let nowhere = Vec::<String>::new();

    // ── administrators configure ──
    let mut clerk = admin.clone();
    clerk.is_admin = false;
    clerk.roles = vec![];
    let e = k.save_connection_def(&clerk, None, &input("other", desc.clone(), None)).await.unwrap_err();
    assert!(matches!(e, Error::Forbidden(_)), "{e}");
    assert!(matches!(k.connection_defs(&clerk).await.unwrap_err(), Error::Forbidden(_)));
    let listed = k.connection_defs(&admin).await.unwrap();
    assert_eq!(listed[0]["secrets"], json!(["api_key"]), "the names of its secrets, never their values: {}", listed[0]);
    assert!(!listed[0].to_string().contains(SECRET));
    let bad = input("broken", json!({"base": "ftp://x.test"}), None);
    assert!(k.save_connection_def(&admin, None, &bad).await.unwrap_err().to_string().contains("https"));

    // ── a call: authenticated, its result mapped, once per key ──
    let label = call("carrier", "create_label", json!({"weight": 3, "ref": "P-1"}), Some("parcel-1"));
    let r = connections::call(&k, &admin, None, &label).await.unwrap();
    assert_eq!(r, json!({"tracking": "TRK-123", "cost": 7.5}));
    let sent = seen.lock().unwrap().last().cloned().unwrap();
    assert!(
        sent.contains(&format!("authorization: Bearer {SECRET}")) && sent.contains("idempotency-key: parcel-1") && sent.contains("x-account: acme"),
        "{sent}"
    );
    assert!(sent.ends_with("{\"weight\": 3, \"ref\": \"P-1\"}"), "{sent}");
    let before = seen.lock().unwrap().len();
    assert_eq!(connections::call(&k, &admin, None, &label).await.unwrap(), r, "the same key gets the first result ...");
    assert_eq!(seen.lock().unwrap().len(), before, "... and calls nobody");
    let other = call("carrier", "create_label", json!({"weight": 4, "ref": "P-1"}), Some("parcel-1"));
    assert!(matches!(connections::call(&k, &admin, None, &other).await.unwrap_err(), Error::Conflict(_)), "the same key with other inputs is refused");
    let e = connections::call(&k, &admin, None, &call("carrier", "create_label", json!({"weight": 1}), None)).await.unwrap_err();
    assert!(e.to_string().contains("needs a key"), "{e}");
    let e = connections::call(&k, &admin, None, &call("carrier", "create_label", json!({"weight": 1, "colour": "red"}), Some("k2"))).await.unwrap_err();
    assert!(e.to_string().contains("no input colour"), "{e}");
    // Values in a path are encoded, in a query too: they cannot change where the call goes.
    connections::call(&k, &admin, None, &call("carrier", "find", json!({"q": "a&b=c"}), None)).await.unwrap();
    assert!(seen.lock().unwrap().last().unwrap().starts_with("GET /v1/ok?q=a%26b%3Dc "));
    let _ = connections::call(&k, &admin, None, &call("carrier", "lookup", json!({"id": "../../admin"}), None)).await;
    assert!(seen.lock().unwrap().last().unwrap().starts_with("GET /v1/ok/..%2F..%2Fadmin "));

    // ── who may use it ──
    let e = connections::call(&k, &clerk, None, &call("carrier", "find", json!({}), None)).await.unwrap_err();
    assert!(matches!(e, Error::Forbidden(_)), "a person without its role: {e}");
    let mut shipper = clerk.clone();
    shipper.roles = vec!["Shipper".into()];
    connections::call(&k, &shipper, None, &call("carrier", "find", json!({}), None)).await.expect("one holding its role");
    connections::call(&k, &clerk, Some("depot"), &call("carrier", "find", json!({}), None)).await.expect("an app it lists");
    assert!(matches!(connections::call(&k, &clerk, Some("other"), &call("carrier", "find", json!({}), None)).await.unwrap_err(), Error::Forbidden(_)));

    // ── outcomes: a refusal is final, with its words, a secret it echoes masked; "later" is retried ──
    let e = connections::call(&k, &admin, None, &call("carrier", "echo", json!({}), None)).await.unwrap_err();
    assert!(matches!(e, Error::Invalid(_)) && e.to_string().contains("400") && e.to_string().contains("••••••") && !e.to_string().contains(SECRET), "{e}");
    let e = connections::call(&k, &admin, None, &call("carrier", "refuse", json!({}), Some("r1"))).await.unwrap_err();
    assert_eq!(e.to_string(), "422: weight missing");
    let e = connections::call(&k, &admin, None, &call("carrier", "slow", json!({}), None)).await.unwrap_err();
    assert!(matches!(e, Error::Unavailable(_)), "past its time limit, worth trying again: {e}");
    let e = connections::call(&k, &admin, None, &call("carrier", "big", json!({}), None)).await.unwrap_err();
    assert!(e.to_string().contains("larger than 1000 bytes"), "{e}");

    // ── redirects: followed on its own hosts only, each hop checked again ──
    assert_eq!(connections::call(&k, &admin, None, &call("carrier", "hop", json!({}), None)).await.unwrap(), json!({"ok": true}));
    let e = connections::call(&k, &admin, None, &call("carrier", "hop_private", json!({}), None)).await.unwrap_err();
    assert!(e.to_string().contains("10.0.0.1 is not one of the hosts"), "{e}");
    let e = connections::call(&k, &admin, None, &call("carrier", "hop_localhost", json!({}), None)).await.unwrap_err();
    assert!(e.to_string().contains("localhost is not one of the hosts"), "{e}");

    // ── addresses that are not public, and other schemes, are refused, even when the description lists them ──
    for (name, base, hosts, said) in [
        ("loopback", format!("http://localhost:{port}/v1"), json!([]), "https only"),
        ("loopback_tls", format!("https://localhost:{port}/v1"), json!([]), "private, loopback"),
        ("metadata", "https://169.254.169.254/latest".to_string(), json!([]), "private, loopback"),
        ("private", "https://10.1.2.3/".to_string(), json!([]), "private, loopback"),
        ("v6", "https://[::1]/".to_string(), json!([]), "private, loopback"),
        ("listed", format!("https://localhost:{port}/v1"), json!(["localhost"]), "private, loopback"),
    ] {
        let d = json!({"base": base, "allowed_hosts": hosts, "operations": {"get": {"path": "/x"}}});
        k.save_connection_def(&admin, None, &input(name, d, None)).await.unwrap();
        let e = connections::call(&k, &admin, None, &call(name, "get", json!({}), None)).await.unwrap_err();
        assert!(e.to_string().contains(said), "{name}: {e}");
    }

    // ── other ways to authenticate ──
    for (name, auth, header) in [
        ("hdr", json!({"type": "header", "header": "x-api-key", "secret": "api_key", "prefix": "Key "}), format!("x-api-key: Key {SECRET}")),
        ("basic", json!({"type": "basic", "username": "acme", "secret": "api_key"}), "authorization: Basic ".to_string()),
    ] {
        let d = json!({"base": base, "auth": auth, "operations": {"ok": {"path": "/ok"}}});
        k.save_connection_def(&admin, None, &input(name, d, Some(json!({"api_key": SECRET})))).await.unwrap();
        connections::call(&k, &admin, None, &call(name, "ok", json!({}), None)).await.unwrap();
        assert!(seen.lock().unwrap().last().unwrap().contains(&header), "{name}");
    }
    let d = json!({"base": base, "auth": {"type": "signed", "header": "x-signature", "secret": "signing", "timestamp_header": "x-timestamp", "prefix": "sha256="},
                   "operations": {"post": {"path": "/ok", "method": "POST", "body": "{\"a\": 1}", "changes": false}}});
    k.save_connection_def(&admin, None, &input("signed", d, Some(json!({"signing": SIGNING})))).await.unwrap();
    connections::call(&k, &admin, None, &call("signed", "post", json!({}), None)).await.unwrap();
    let sent = seen.lock().unwrap().last().cloned().unwrap();
    let ts = sent.lines().find_map(|l| l.strip_prefix("x-timestamp: ")).unwrap().trim().to_string();
    let sig = sent.lines().find_map(|l| l.strip_prefix("x-signature: sha256=")).unwrap().trim().to_string();
    use hmac::Mac;
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(SIGNING.as_bytes()).unwrap();
    mac.update(format!("{ts}.{{\"a\": 1}}").as_bytes());
    assert_eq!(sig, hex::encode(mac.finalize().into_bytes()), "HMAC-SHA256 of '<timestamp>.<body>'");
    let d = json!({"base": base, "auth": {"type": "bearer", "secret": "missing"}, "operations": {"ok": {"path": "/ok"}}});
    k.save_connection_def(&admin, None, &input("nokey", d, None)).await.unwrap();
    let e = connections::call(&k, &admin, None, &call("nokey", "ok", json!({}), None)).await.unwrap_err();
    assert!(e.to_string().contains("has no secret missing"), "{e}");

    // ── a test connection answers from its fixtures and calls nobody ──
    let d = json!({"test": true, "operations": {"quote": {"result": {"amount": "/amount"}, "fixture": {"status": 200, "body": {"amount": 12}}}}});
    let fixture = k.save_connection_def(&admin, None, &input("fixture", d, None)).await.unwrap();
    let before = seen.lock().unwrap().len();
    assert_eq!(connections::call(&k, &admin, None, &call("fixture", "quote", json!({}), None)).await.unwrap(), json!({"amount": 12}));
    assert_eq!(k.try_connection(&admin, fixture, "quote", &json!({}), None).await.unwrap()["result"], json!({"amount": 12}));
    assert_eq!(seen.lock().unwrap().len(), before);

    // ── a connection turned off is not called ──
    let mut off = input("fixture", json!({"test": true, "operations": {"quote": {}}}), None);
    off.enabled = false;
    k.save_connection_def(&admin, Some(fixture), &off).await.unwrap();
    assert!(connections::call(&k, &admin, None, &call("fixture", "quote", json!({}), None)).await.unwrap_err().to_string().contains("turned off"));

    // ── the `call` effect: inline, its result for the next effect; queued, retried while the service says "later" ──
    let ship = json!({"name": "x_ship", "label": "Ship", "effects": [
        {"type": "call", "connection": "carrier", "operation": "create_label", "inputs": {"weight": "doc.weight", "ref": "doc.label"}},
        {"type": "set_fields", "values": {"tracking": "results[0].tracking"}},
        {"type": "call", "connection": "carrier", "operation": "flaky", "queue": true}]});
    let add: NewCustomization = serde_json::from_value(json!({"entity": "Parcel", "op": {"op": "add_action", "action": ship}})).unwrap();
    k.batch_customizations(&admin, vec![add], false).await.map_err(|e| e.1).unwrap();
    let admin = k.load_ctx(admin.tenant, admin.user, None, "it".into()).await.unwrap();
    let parcel = k.insert(&admin, "Parcel", obj(json!({"label": "P-9", "weight": 2}))).await.unwrap();
    let id: Uuid = parcel["id"].as_str().unwrap().parse().unwrap();
    k.run_action(&admin, "Parcel", id, "x_ship", json!({})).await.unwrap();
    assert_eq!(k.get(&admin, "Parcel", id, false).await.unwrap()["tracking"], "TRK-123");
    let sent = seen.lock().unwrap().iter().rev().find(|s| s.starts_with("POST /v1/labels")).cloned().unwrap();
    assert!(sent.contains(&format!("idempotency-key: action:Parcel.x_ship:{id}:v1:0")), "the run's own key: {sent}");
    drain(&k).await;
    let flaky: Vec<String> = seen.lock().unwrap().iter().filter(|s| s.starts_with("POST /v1/flaky")).cloned().collect();
    assert_eq!(flaky.len(), 2, "503, then again: done");
    let mut tx = k.db.tenant_tx(admin.tenant).await.unwrap();
    let job: (String, i32) =
        sqlx::query_as("select status::text, attempts from job where kind = $1").bind(connections::CALL_KIND).fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(job, ("done".into(), 2));
    // A refusal is not retried.
    let refuse = json!({"name": "x_refuse", "label": "Refuse", "effects": [{"type": "call", "connection": "carrier", "operation": "refuse", "queue": true}]});
    let add: NewCustomization = serde_json::from_value(json!({"entity": "Parcel", "op": {"op": "add_action", "action": refuse}})).unwrap();
    k.batch_customizations(&admin, vec![add], false).await.map_err(|e| e.1).unwrap();
    let admin = k.load_ctx(admin.tenant, admin.user, None, "it".into()).await.unwrap();
    k.run_action(&admin, "Parcel", id, "x_refuse", json!({})).await.unwrap();
    let before = seen.lock().unwrap().iter().filter(|s| s.starts_with("POST /v1/refuse")).count();
    drain(&k).await;
    assert_eq!(seen.lock().unwrap().iter().filter(|s| s.starts_with("POST /v1/refuse")).count(), before + 1, "called once, not retried");

    // ── through the capability gate ──
    let inv =
        Invocation::new("ferrum.call", json!({"connection": "carrier", "operation": "create_label", "inputs": {"weight": 5, "ref": "G-1"}})).key("gate-1");
    let r = k.invoke(&admin, inv.clone()).await.unwrap();
    assert_eq!(r.result["tracking"], "TRK-123");
    let before = seen.lock().unwrap().len();
    assert!(k.invoke(&admin, inv).await.unwrap().repeated);
    assert_eq!(seen.lock().unwrap().len(), before);
    assert!(
        k.invoke(&clerk, Invocation::new("ferrum.call", json!({"connection": "carrier", "operation": "find"}))).await.is_err(),
        "an administrator's capability"
    );

    // ── the log: every call, no bodies; the debug capture redacted ──
    let log = k.connection_log(&admin, carrier, 100).await.unwrap();
    assert!(log.iter().any(|l| l["outcome"] == "ok" && l["entity"] == "Parcel" && l["record_id"] == json!(id)), "the record it was about");
    assert!(log.iter().any(|l| l["outcome"] == "temporary" && l["status"] == 503));
    let captured = log.iter().find(|l| l["operation"] == "create_label" && !l["debug"].is_null()).expect("captured while debug is on");
    assert_eq!(captured["debug"]["request"]["headers"]["authorization"], "••••••");
    assert!(log.iter().all(|l| !l.to_string().contains(SECRET)));

    secret_inputs(&k, &admin, &seen).await;
    secret_answers(&k, &admin, &base).await;
    let signed = signing_tokens(&k, &admin, &base, &seen).await;
    being_called(&k, &admin).await;
    answering(&k, &admin).await;
    payment_providers(&k, &admin, &base, &seen).await;
    answers(&k, &admin, &base, &seen).await;
    files(&k, &admin, &base, &seen).await;
    pulling(&k, &admin, &base, &seen).await;
    let mut signed_in = signing_in(&k, &admin, &base, &seen).await;
    signed_in.extend(sessions(&k, &admin, &base, &seen).await);
    erasing(&k, &admin, &seen, store).await;
    operating(&k, &admin, &base).await;

    // ── secrets rest nowhere: not the log, the capture, the audit trail, the jobs ──
    let mut never: Vec<&str> = vec![SECRET, SIGNING, INBOUND, TOKEN, CLIENT, REFRESH, "Xy9-access", "wh-Ee42-merged"];
    never.extend(signed_in.iter().map(String::as_str));
    never.extend(signed.iter().map(String::as_str));
    assert_eq!(rests(&k, &never).await, nowhere);
}
