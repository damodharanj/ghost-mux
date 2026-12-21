//! Access control for the web dashboard and API.
//!
//! * An **access key** (generated on first start, printed on the console) is the
//!   root credential: the web UI logs in with it, and programmatic clients send it
//!   as `Authorization: Bearer <key>`.
//! * A login yields an HttpOnly **session cookie**, bound to the origin it was
//!   obtained from.
//! * Once logged in, a device can register a **passkey** (WebAuthn, platform
//!   authenticator, user verification required), so later visits unlock with
//!   Face ID / Touch ID / fingerprint instead of the key.
//!
//! Everything is persisted (mode 0600) in `<data dir>/server-state.json`, along with
//! the Web Push key and subscriptions.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use p256::ecdsa::signature::Verifier;
use p256::ecdsa::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::crypto::{b64_decode, b64url, cbor_decode, constant_time_eq, random_token, sha256, sha256_hex, Cbor};
use crate::push::{Subscription, Vapid};

pub const SESSION_COOKIE: &str = "gm_session";
/// A session not used for this long must log in again.
const SESSION_IDLE_SECS: u64 = 7 * 24 * 60 * 60;
/// No session lives longer than this.
const SESSION_MAX_SECS: u64 = 30 * 24 * 60 * 60;
/// `last_seen` is written to disk at most this often per session.
const TOUCH_GRANULARITY_SECS: u64 = 5 * 60;
const CHALLENGE_TTL: Duration = Duration::from_secs(5 * 60);
const MAX_PASSKEYS: usize = 32;
const MAX_SESSIONS: usize = 200;
const MAX_SUBSCRIPTIONS: usize = 64;

// WebAuthn authenticator data flags.
const FLAG_UP: u8 = 0x01;
const FLAG_UV: u8 = 0x04;
const FLAG_AT: u8 = 0x40;
const COSE_ALG_ES256: i128 = -7;

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Session {
    /// SHA-256 of the cookie value; the value itself is never stored.
    token_hash: String,
    created_at: u64,
    last_seen: u64,
    /// "key" or "passkey".
    method: String,
    /// Origin the session was created from; the cookie only works from there.
    origin: String,
    label: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Passkey {
    /// Credential id, base64url.
    pub id: String,
    /// P-256 public key, uncompressed SEC1, base64url.
    public_key: String,
    sign_count: u32,
    pub rp_id: String,
    pub name: String,
    pub created_at: u64,
    pub last_used: u64,
}

#[derive(Serialize, Deserialize, Default)]
struct Persisted {
    #[serde(default)]
    access_key: String,
    #[serde(default)]
    webauthn_user_id: String,
    #[serde(default)]
    sessions: Vec<Session>,
    #[serde(default)]
    passkeys: Vec<Passkey>,
    #[serde(default)]
    vapid_private: String,
    #[serde(default)]
    push_subscriptions: Vec<Subscription>,
}

enum ChallengeKind {
    Register { rp_id: String, origin: String },
    Login { rp_id: String, origin: String },
}

struct Challenge {
    kind: ChallengeKind,
    expires: Instant,
}

/// Who made a request.
#[derive(Clone, Debug)]
pub struct Principal {
    /// "key" (bearer), "session-key", "session-passkey" or "open" (auth disabled).
    pub method: String,
    session: Option<String>,
}

/// What an `/auth/*` handler answers.
pub struct Reply {
    pub status: u16,
    pub body: Value,
    pub set_cookie: Option<String>,
}

impl Reply {
    fn ok(body: Value) -> Self {
        Reply { status: 200, body, set_cookie: None }
    }
    fn err(status: u16, message: &str) -> Self {
        Reply { status, body: json!({ "status": "error", "error": message }), set_cookie: None }
    }
}

/// The parts of a request the auth layer looks at.
pub struct RequestInfo<'a> {
    pub headers: &'a [String],
}

impl RequestInfo<'_> {
    pub fn header(&self, name: &str) -> Option<String> {
        header_value(self.headers, name)
    }

    pub fn origin(&self) -> Option<String> {
        self.header("origin").filter(|o| o != "null")
    }

    fn cookie(&self, name: &str) -> Option<String> {
        self.headers.iter().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            if !key.trim().eq_ignore_ascii_case("cookie") {
                return None;
            }
            value.split(';').find_map(|pair| {
                let (k, v) = pair.trim().split_once('=')?;
                (k == name).then(|| v.to_string())
            })
        })
    }

    fn bearer(&self) -> Option<String> {
        let value = self.header("authorization")?;
        let (scheme, token) = value.split_once(' ')?;
        scheme.eq_ignore_ascii_case("bearer").then(|| token.trim().to_string())
    }

    fn label(&self) -> String {
        let ua = self.header("user-agent").unwrap_or_default();
        let device = ["iPhone", "iPad", "Android", "Macintosh", "Windows", "Linux", "CrOS"]
            .into_iter()
            .find(|d| ua.contains(d))
            .map(|d| if d == "Macintosh" { "Mac" } else if d == "CrOS" { "ChromeOS" } else { d })
            .unwrap_or("Browser");
        let browser = if ua.contains("Edg/") {
            "Edge"
        } else if ua.contains("Firefox/") || ua.contains("FxiOS") {
            "Firefox"
        } else if ua.contains("Chrome/") || ua.contains("CriOS") {
            "Chrome"
        } else if ua.contains("Safari/") {
            "Safari"
        } else {
            ""
        };
        if browser.is_empty() { device.to_string() } else { format!("{browser} on {device}") }
    }
}

/// Value of a request header, matched case-insensitively.
pub fn header_value(headers: &[String], name: &str) -> Option<String> {
    headers.iter().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim().to_string())
    })
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// The WebAuthn relying party id for an origin: its host name, without the port.
fn rp_id_of(origin: &str) -> Option<String> {
    let rest = origin.split_once("://")?.1;
    let host = rest.split('/').next()?;
    let host = if host.starts_with('[') {
        host.split(']').next()?.trim_start_matches('[')
    } else {
        host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host)
    };
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

pub struct AuthOptions {
    pub enabled: bool,
    pub data_dir: PathBuf,
    /// Overrides the stored key (`--access-key` / `GHOST_MUX_ACCESS_KEY`).
    pub access_key: Option<String>,
    /// Replace the stored key with a new one and sign every session out.
    pub reset_key: bool,
}

pub struct Auth {
    pub enabled: bool,
    path: PathBuf,
    data: Mutex<Persisted>,
    challenges: Mutex<HashMap<String, Challenge>>,
    /// Key given on the command line or environment; not written to disk.
    key_override: Option<String>,
}

impl Auth {
    pub fn open(opts: AuthOptions) -> Result<Self, String> {
        let path = opts.data_dir.join("server-state.json");
        let mut data: Persisted = match fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).map_err(|e| format!("{} is corrupt: {e}", path.display()))?,
            Err(_) => Persisted::default(),
        };
        let mut dirty = false;
        if data.access_key.is_empty() || opts.reset_key {
            data.access_key = random_token::<24>();
            data.sessions.clear();
            dirty = true;
        }
        if data.webauthn_user_id.is_empty() {
            data.webauthn_user_id = random_token::<16>();
            dirty = true;
        }
        if data.vapid_private.is_empty() {
            data.vapid_private = Vapid::generate_private();
            dirty = true;
        }
        let auth = Auth {
            enabled: opts.enabled,
            path,
            data: Mutex::new(data),
            challenges: Mutex::new(HashMap::new()),
            key_override: opts.access_key.filter(|k| !k.is_empty()),
        };
        if dirty {
            auth.save(&auth.lock())?;
        }
        Ok(auth)
    }

    /// A throwaway store for tests: nothing is written outside `dir`.
    #[cfg(test)]
    pub fn for_tests(enabled: bool, dir: &Path, key: &str) -> Self {
        Auth::open(AuthOptions {
            enabled,
            data_dir: dir.to_path_buf(),
            access_key: Some(key.to_string()),
            reset_key: false,
        })
        .unwrap()
    }

    fn lock(&self) -> MutexGuard<'_, Persisted> {
        self.data.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn save(&self, data: &Persisted) -> Result<(), String> {
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
        let text = serde_json::to_string_pretty(data).map_err(|e| e.to_string())?;
        let tmp = self.path.with_extension("json.tmp");
        write_private(&tmp, text.as_bytes()).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
        fs::rename(&tmp, &self.path).map_err(|e| format!("cannot replace {}: {e}", self.path.display()))
    }

    fn save_logged(&self, data: &Persisted) {
        if let Err(e) = self.save(data) {
            eprintln!("auth: {e}");
        }
    }

    pub fn access_key(&self) -> String {
        self.key_override.clone().unwrap_or_else(|| self.lock().access_key.clone())
    }

    pub fn state_path(&self) -> &Path {
        &self.path
    }

    fn key_matches(&self, candidate: &str) -> bool {
        constant_time_eq(candidate.trim().as_bytes(), self.access_key().as_bytes())
    }

    /// Who is making this request, if anyone the server accepts.
    pub fn authenticate(&self, req: &RequestInfo) -> Option<Principal> {
        if !self.enabled {
            return Some(Principal { method: "open".into(), session: None });
        }
        if let Some(token) = req.bearer() {
            if self.key_matches(&token) {
                return Some(Principal { method: "key".into(), session: None });
            }
        }
        let token = req.cookie(SESSION_COOKIE)?;
        let hash = sha256_hex(token.as_bytes());
        let now = now_secs();
        let mut data = self.lock();
        let idx = data.sessions.iter().position(|s| s.token_hash == hash)?;
        let session = &data.sessions[idx];
        if now.saturating_sub(session.last_seen) > SESSION_IDLE_SECS
            || now.saturating_sub(session.created_at) > SESSION_MAX_SECS
        {
            data.sessions.remove(idx);
            self.save_logged(&data);
            return None;
        }
        // The cookie only works from the origin that logged in (a page on another
        // port of the same host would otherwise get it too).
        if let Some(origin) = req.origin() {
            if origin != session.origin {
                return None;
            }
        }
        let method = format!("session-{}", session.method);
        if now.saturating_sub(session.last_seen) > TOUCH_GRANULARITY_SECS {
            data.sessions[idx].last_seen = now;
            self.save_logged(&data);
        }
        Some(Principal { method, session: Some(hash) })
    }

    fn new_session(&self, req: &RequestInfo, method: &str) -> Result<String, String> {
        let origin = req.origin().ok_or("missing Origin header")?;
        let token = random_token::<32>();
        let now = now_secs();
        let mut data = self.lock();
        data.sessions.retain(|s| {
            now.saturating_sub(s.last_seen) <= SESSION_IDLE_SECS && now.saturating_sub(s.created_at) <= SESSION_MAX_SECS
        });
        if data.sessions.len() >= MAX_SESSIONS {
            data.sessions.sort_by_key(|s| s.last_seen);
            data.sessions.remove(0);
        }
        data.sessions.push(Session {
            token_hash: sha256_hex(token.as_bytes()),
            created_at: now,
            last_seen: now,
            method: method.to_string(),
            origin: origin.clone(),
            label: req.label(),
        });
        self.save(&data)?;
        let secure = if origin.starts_with("https://") { "; Secure" } else { "" };
        Ok(format!(
            "{SESSION_COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={SESSION_MAX_SECS}{secure}"
        ))
    }

    fn clear_cookie() -> String {
        format!("{SESSION_COOKIE}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0")
    }

    // --- /auth/* -------------------------------------------------------------

    pub fn handle(&self, path: &str, req: &RequestInfo, body: &Value) -> Reply {
        let principal = self.authenticate(req);
        let needs_login = || Reply::err(401, "Not logged in");
        match path {
            "/auth/status" => {
                let data = self.lock();
                Reply::ok(json!({
                    "status": "success",
                    "enabled": self.enabled,
                    "authenticated": principal.is_some(),
                    "method": principal.as_ref().map(|p| p.method.clone()),
                    "passkeys": data.passkeys.len(),
                }))
            }
            "/auth/login" => {
                if !self.enabled {
                    return Reply::ok(json!({ "status": "success" }));
                }
                let key = body.get("key").and_then(|k| k.as_str()).unwrap_or("");
                if !self.key_matches(key) {
                    // Slow down guessing; the key is long enough that this is a courtesy.
                    std::thread::sleep(Duration::from_millis(750));
                    return Reply::err(401, "That access key is not right");
                }
                match self.new_session(req, "key") {
                    Ok(cookie) => Reply { set_cookie: Some(cookie), ..Reply::ok(json!({ "status": "success" })) },
                    Err(e) => Reply::err(400, &e),
                }
            }
            "/auth/logout" => {
                if let Some(hash) = principal.and_then(|p| p.session) {
                    let mut data = self.lock();
                    data.sessions.retain(|s| s.token_hash != hash);
                    self.save_logged(&data);
                }
                Reply { set_cookie: Some(Self::clear_cookie()), ..Reply::ok(json!({ "status": "success" })) }
            }
            "/auth/passkey/register-options" => match principal {
                Some(_) => self.register_options(req),
                None => needs_login(),
            },
            "/auth/passkey/register" => match principal {
                Some(_) => self.register(body),
                None => needs_login(),
            },
            "/auth/passkey/login-options" => self.login_options(req),
            "/auth/passkey/login" => self.login(req, body),
            "/auth/passkeys" => match principal {
                Some(_) => {
                    let data = self.lock();
                    let list: Vec<Value> = data
                        .passkeys
                        .iter()
                        .map(|p| json!({ "id": p.id, "name": p.name, "rp_id": p.rp_id, "created_at": p.created_at, "last_used": p.last_used }))
                        .collect();
                    Reply::ok(json!({ "status": "success", "passkeys": list }))
                }
                None => needs_login(),
            },
            "/auth/passkey/delete" => match principal {
                Some(_) => {
                    let id = body.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    let mut data = self.lock();
                    let before = data.passkeys.len();
                    data.passkeys.retain(|p| p.id != id);
                    if data.passkeys.len() == before {
                        return Reply::err(404, "No such passkey");
                    }
                    self.save_logged(&data);
                    Reply::ok(json!({ "status": "success" }))
                }
                None => needs_login(),
            },
            _ => Reply::err(404, "Unknown auth endpoint"),
        }
    }

    fn issue_challenge(&self, kind: ChallengeKind) -> String {
        let challenge = random_token::<32>();
        let mut challenges = self.challenges.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        challenges.retain(|_, c| c.expires > now);
        if challenges.len() > 1000 {
            challenges.clear();
        }
        challenges.insert(challenge.clone(), Challenge { kind, expires: now + CHALLENGE_TTL });
        challenge
    }

    fn take_challenge(&self, challenge: &str) -> Option<ChallengeKind> {
        let mut challenges = self.challenges.lock().unwrap_or_else(|e| e.into_inner());
        let entry = challenges.remove(challenge)?;
        (entry.expires > Instant::now()).then_some(entry.kind)
    }

    fn register_options(&self, req: &RequestInfo) -> Reply {
        let Some(origin) = req.origin() else { return Reply::err(400, "missing Origin header") };
        let Some(rp_id) = rp_id_of(&origin) else { return Reply::err(400, "cannot derive a relying party id") };
        let challenge = self.issue_challenge(ChallengeKind::Register { rp_id: rp_id.clone(), origin });
        let data = self.lock();
        let exclude: Vec<Value> = data
            .passkeys
            .iter()
            .filter(|p| p.rp_id == rp_id)
            .map(|p| json!({ "type": "public-key", "id": p.id }))
            .collect();
        Reply::ok(json!({
            "status": "success",
            "publicKey": {
                "challenge": challenge,
                "rp": { "id": rp_id, "name": "Ghost-mux" },
                "user": { "id": data.webauthn_user_id, "name": "ghost-mux", "displayName": "Ghost-mux" },
                "pubKeyCredParams": [{ "type": "public-key", "alg": COSE_ALG_ES256 }],
                "authenticatorSelection": {
                    "authenticatorAttachment": "platform",
                    "userVerification": "required",
                    "residentKey": "preferred",
                    "requireResidentKey": false
                },
                "excludeCredentials": exclude,
                "attestation": "none",
                "timeout": 120000
            }
        }))
    }

    fn register(&self, body: &Value) -> Reply {
        match self.verify_registration(body) {
            Ok(passkey) => {
                let mut data = self.lock();
                if data.passkeys.len() >= MAX_PASSKEYS {
                    return Reply::err(400, "Too many passkeys; remove one first");
                }
                data.passkeys.retain(|p| p.id != passkey.id);
                let id = passkey.id.clone();
                data.passkeys.push(passkey);
                match self.save(&data) {
                    Ok(()) => Reply::ok(json!({ "status": "success", "id": id })),
                    Err(e) => Reply::err(500, &e),
                }
            }
            Err(e) => Reply::err(400, &e),
        }
    }

    fn verify_registration(&self, body: &Value) -> Result<Passkey, String> {
        let field = |name: &str| -> Result<Vec<u8>, String> {
            body.get(name).and_then(|v| v.as_str()).and_then(b64_decode).ok_or(format!("missing {name}"))
        };
        let client_data_json = field("clientDataJSON")?;
        let client_data: Value = serde_json::from_slice(&client_data_json).map_err(|_| "bad clientDataJSON")?;
        if client_data["type"] != "webauthn.create" {
            return Err("wrong ceremony type".into());
        }
        let challenge = client_data["challenge"].as_str().ok_or("missing challenge")?;
        let Some(ChallengeKind::Register { rp_id, origin }) = self.take_challenge(challenge) else {
            return Err("unknown or expired challenge; try again".into());
        };
        if client_data["origin"].as_str() != Some(origin.as_str()) {
            return Err("origin mismatch".into());
        }

        let (attestation, _) = cbor_decode(&field("attestationObject")?)?;
        let auth_data = attestation.get_text("authData").and_then(Cbor::as_bytes).ok_or("missing authData")?;
        let flags = check_auth_data(auth_data, &rp_id)?;
        if flags & FLAG_AT == 0 {
            return Err("no credential data in the response".into());
        }
        let sign_count = u32::from_be_bytes(auth_data[33..37].try_into().unwrap());
        // aaguid (16) then the credential id length (2).
        let rest = auth_data.get(37 + 16..).ok_or("authData too short")?;
        if rest.len() < 2 {
            return Err("authData too short".into());
        }
        let id_len = u16::from_be_bytes([rest[0], rest[1]]) as usize;
        let cred_id = rest.get(2..2 + id_len).ok_or("authData too short")?;
        let (cose, _) = cbor_decode(&rest[2 + id_len..])?;
        if cose.get_int(3).and_then(Cbor::as_int) != Some(COSE_ALG_ES256)
            || cose.get_int(1).and_then(Cbor::as_int) != Some(2)
            || cose.get_int(-1).and_then(Cbor::as_int) != Some(1)
        {
            return Err("this authenticator's key type is not supported (need ES256)".into());
        }
        let x = cose.get_int(-2).and_then(Cbor::as_bytes).filter(|b| b.len() == 32).ok_or("bad key x")?;
        let y = cose.get_int(-3).and_then(Cbor::as_bytes).filter(|b| b.len() == 32).ok_or("bad key y")?;
        let mut point = vec![0x04];
        point.extend_from_slice(x);
        point.extend_from_slice(y);
        VerifyingKey::from_sec1_bytes(&point).map_err(|_| "public key is not on the curve")?;

        let id = b64url(cred_id);
        if body.get("id").and_then(|v| v.as_str()).and_then(b64_decode).as_deref() != Some(cred_id) {
            return Err("credential id mismatch".into());
        }
        let name = body
            .get("name")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().chars().take(60).collect::<String>())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Passkey".into());
        let now = now_secs();
        Ok(Passkey { id, public_key: b64url(&point), sign_count, rp_id, name, created_at: now, last_used: now })
    }

    fn login_options(&self, req: &RequestInfo) -> Reply {
        if !self.enabled {
            return Reply::err(400, "Authentication is disabled on this server");
        }
        let Some(origin) = req.origin() else { return Reply::err(400, "missing Origin header") };
        let Some(rp_id) = rp_id_of(&origin) else { return Reply::err(400, "cannot derive a relying party id") };
        let allow: Vec<Value> = self
            .lock()
            .passkeys
            .iter()
            .filter(|p| p.rp_id == rp_id)
            .map(|p| json!({ "type": "public-key", "id": p.id, "transports": ["internal", "hybrid"] }))
            .collect();
        if allow.is_empty() {
            return Reply::err(404, "No passkeys are registered for this address yet");
        }
        let challenge = self.issue_challenge(ChallengeKind::Login { rp_id: rp_id.clone(), origin });
        Reply::ok(json!({
            "status": "success",
            "publicKey": {
                "challenge": challenge,
                "rpId": rp_id,
                "allowCredentials": allow,
                "userVerification": "required",
                "timeout": 120000
            }
        }))
    }

    fn login(&self, req: &RequestInfo, body: &Value) -> Reply {
        if let Err(e) = self.verify_assertion(body) {
            std::thread::sleep(Duration::from_millis(300));
            return Reply::err(401, &e);
        }
        match self.new_session(req, "passkey") {
            Ok(cookie) => Reply { set_cookie: Some(cookie), ..Reply::ok(json!({ "status": "success" })) },
            Err(e) => Reply::err(400, &e),
        }
    }

    fn verify_assertion(&self, body: &Value) -> Result<(), String> {
        let field = |name: &str| -> Result<Vec<u8>, String> {
            body.get(name).and_then(|v| v.as_str()).and_then(b64_decode).ok_or(format!("missing {name}"))
        };
        let client_data_json = field("clientDataJSON")?;
        let auth_data = field("authenticatorData")?;
        let signature = field("signature")?;
        let id = b64url(&field("id")?);

        let client_data: Value = serde_json::from_slice(&client_data_json).map_err(|_| "bad clientDataJSON")?;
        if client_data["type"] != "webauthn.get" {
            return Err("wrong ceremony type".into());
        }
        let challenge = client_data["challenge"].as_str().ok_or("missing challenge")?;
        let Some(ChallengeKind::Login { rp_id, origin }) = self.take_challenge(challenge) else {
            return Err("unknown or expired challenge; try again".into());
        };
        if client_data["origin"].as_str() != Some(origin.as_str()) {
            return Err("origin mismatch".into());
        }

        let mut data = self.lock();
        let passkey = data.passkeys.iter_mut().find(|p| p.id == id && p.rp_id == rp_id).ok_or("unknown passkey")?;
        check_auth_data(&auth_data, &passkey.rp_id)?;

        let key_bytes = b64_decode(&passkey.public_key).ok_or("stored key is corrupt")?;
        let key = VerifyingKey::from_sec1_bytes(&key_bytes).map_err(|_| "stored key is corrupt")?;
        let sig = Signature::from_der(&signature).map_err(|_| "bad signature encoding")?;
        let sig = sig.normalize_s().unwrap_or(sig);
        let mut message = auth_data.clone();
        message.extend_from_slice(&sha256(&client_data_json));
        key.verify(&message, &sig).map_err(|_| "signature check failed")?;

        let count = u32::from_be_bytes(auth_data[33..37].try_into().unwrap());
        if count != 0 && passkey.sign_count != 0 && count <= passkey.sign_count {
            return Err("this passkey's counter went backwards (possible clone)".into());
        }
        passkey.sign_count = count;
        passkey.last_used = now_secs();
        self.save_logged(&data);
        Ok(())
    }

    // --- Web Push storage ----------------------------------------------------

    pub fn vapid(&self, subject: String) -> Option<Vapid> {
        Vapid::from_private(&self.lock().vapid_private, subject)
    }

    pub fn push_subscriptions(&self) -> Vec<Subscription> {
        self.lock().push_subscriptions.clone()
    }

    pub fn add_subscription(&self, sub: Subscription) -> Result<(), String> {
        if !sub.endpoint.starts_with("https://") {
            return Err("push endpoint must be https".into());
        }
        let p256dh = b64_decode(&sub.p256dh).ok_or("bad p256dh")?;
        p256::PublicKey::from_sec1_bytes(&p256dh).map_err(|_| "bad p256dh")?;
        if b64_decode(&sub.auth).map(|a| a.len()) != Some(16) {
            return Err("bad auth secret".into());
        }
        let mut data = self.lock();
        data.push_subscriptions.retain(|s| s.endpoint != sub.endpoint);
        if data.push_subscriptions.len() >= MAX_SUBSCRIPTIONS {
            data.push_subscriptions.remove(0);
        }
        data.push_subscriptions.push(sub);
        self.save(&data)
    }

    pub fn remove_subscription(&self, endpoint: &str) -> bool {
        let mut data = self.lock();
        let before = data.push_subscriptions.len();
        data.push_subscriptions.retain(|s| s.endpoint != endpoint);
        let removed = data.push_subscriptions.len() != before;
        if removed {
            self.save_logged(&data);
        }
        removed
    }
}

/// Checks the fixed part of authenticator data; returns its flags.
fn check_auth_data(auth_data: &[u8], rp_id: &str) -> Result<u8, String> {
    if auth_data.len() < 37 {
        return Err("authenticator data too short".into());
    }
    if auth_data[..32] != sha256(rp_id.as_bytes()) {
        return Err("passkey belongs to a different site".into());
    }
    let flags = auth_data[32];
    if flags & FLAG_UP == 0 {
        return Err("user presence was not confirmed".into());
    }
    if flags & FLAG_UV == 0 {
        return Err("biometric / device verification was not performed".into());
    }
    Ok(flags)
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::signature::Signer;
    use p256::ecdsa::SigningKey;

    const ORIGIN: &str = "https://box.example.ts.net";

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ghost_mux_auth_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn headers(extra: &[&str]) -> Vec<String> {
        let mut h = vec![format!("Origin: {ORIGIN}"), "User-Agent: Mozilla/5.0 (iPhone) Safari/605".to_string()];
        h.extend(extra.iter().map(|s| s.to_string()));
        h
    }

    fn cookie_of(reply: &Reply) -> String {
        let cookie = reply.set_cookie.as_ref().expect("a cookie");
        cookie.split(';').next().unwrap().to_string()
    }

    /// Builds what a platform authenticator would return.
    struct FakeAuthenticator {
        key: SigningKey,
        cred_id: Vec<u8>,
        counter: u32,
    }

    impl FakeAuthenticator {
        fn new() -> Self {
            FakeAuthenticator {
                key: SigningKey::random(&mut p256::elliptic_curve::rand_core::OsRng),
                cred_id: vec![7u8; 20],
                counter: 0,
            }
        }

        fn auth_data(&self, rp_id: &str, flags: u8, with_credential: bool) -> Vec<u8> {
            let mut data = sha256(rp_id.as_bytes()).to_vec();
            data.push(flags);
            data.extend_from_slice(&self.counter.to_be_bytes());
            if with_credential {
                data.extend_from_slice(&[0u8; 16]);
                data.extend_from_slice(&(self.cred_id.len() as u16).to_be_bytes());
                data.extend_from_slice(&self.cred_id);
                let point = self.key.verifying_key().to_encoded_point(false);
                let (x, y) = (point.x().unwrap(), point.y().unwrap());
                // COSE_Key {1: 2, 3: -7, -1: 1, -2: x, -3: y}
                data.extend_from_slice(&[0xa5, 0x01, 0x02, 0x03, 0x26, 0x20, 0x01, 0x21, 0x58, 0x20]);
                data.extend_from_slice(x);
                data.extend_from_slice(&[0x22, 0x58, 0x20]);
                data.extend_from_slice(y);
            }
            data
        }

        fn create(&mut self, challenge: &str, flags: u8) -> Value {
            let client_data = json!({ "type": "webauthn.create", "challenge": challenge, "origin": ORIGIN }).to_string();
            let auth_data = self.auth_data("box.example.ts.net", flags | FLAG_AT, true);
            // {"fmt": "none", "attStmt": {}, "authData": bytes}
            let mut att = vec![0xa3, 0x63, b'f', b'm', b't', 0x64, b'n', b'o', b'n', b'e'];
            att.extend_from_slice(&[0x67, b'a', b't', b't', b'S', b't', b'm', b't', 0xa0]);
            att.extend_from_slice(&[0x68, b'a', b'u', b't', b'h', b'D', b'a', b't', b'a', 0x59]);
            att.extend_from_slice(&(auth_data.len() as u16).to_be_bytes());
            att.extend_from_slice(&auth_data);
            json!({
                "id": b64url(&self.cred_id),
                "clientDataJSON": b64url(client_data.as_bytes()),
                "attestationObject": b64url(&att),
                "name": "Test phone",
            })
        }

        fn get(&mut self, challenge: &str, origin: &str) -> Value {
            self.counter += 1;
            let client_data = json!({ "type": "webauthn.get", "challenge": challenge, "origin": origin }).to_string();
            let auth_data = self.auth_data("box.example.ts.net", FLAG_UP | FLAG_UV, false);
            let mut message = auth_data.clone();
            message.extend_from_slice(&sha256(client_data.as_bytes()));
            let sig: Signature = self.key.sign(&message);
            json!({
                "id": b64url(&self.cred_id),
                "clientDataJSON": b64url(client_data.as_bytes()),
                "authenticatorData": b64url(&auth_data),
                "signature": b64url(sig.to_der().as_bytes()),
            })
        }
    }

    fn challenge_of(reply: &Reply) -> String {
        reply.body["publicKey"]["challenge"].as_str().unwrap().to_string()
    }

    #[test]
    fn key_login_sets_an_origin_bound_session() {
        let dir = temp_dir("key");
        let auth = Auth::for_tests(true, &dir, "secret-key");
        let h = headers(&[]);
        let req = RequestInfo { headers: &h };
        assert!(auth.authenticate(&req).is_none());
        assert_eq!(auth.handle("/auth/login", &req, &json!({ "key": "nope" })).status, 401);

        let reply = auth.handle("/auth/login", &req, &json!({ "key": "secret-key" }));
        assert_eq!(reply.status, 200);
        assert!(reply.set_cookie.as_ref().unwrap().contains("HttpOnly"));
        assert!(reply.set_cookie.as_ref().unwrap().contains("Secure"));
        let cookie = format!("Cookie: other=1; {}", cookie_of(&reply));

        let with_cookie = headers(&[&cookie]);
        let principal = auth.authenticate(&RequestInfo { headers: &with_cookie }).expect("logged in");
        assert_eq!(principal.method, "session-key");

        // The same cookie sent by a page from another origin is refused.
        let foreign = vec![cookie.clone(), "Origin: http://box.example.ts.net:5173".to_string()];
        assert!(auth.authenticate(&RequestInfo { headers: &foreign }).is_none());

        // Bearer key works without a cookie.
        let bearer = vec!["Authorization: Bearer secret-key".to_string()];
        assert_eq!(auth.authenticate(&RequestInfo { headers: &bearer }).unwrap().method, "key");

        // Logging out ends the session.
        auth.handle("/auth/logout", &RequestInfo { headers: &with_cookie }, &json!({}));
        assert!(auth.authenticate(&RequestInfo { headers: &with_cookie }).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn passkey_registration_and_biometric_login() {
        let dir = temp_dir("passkey");
        let auth = Auth::for_tests(true, &dir, "k");
        let h = headers(&[]);
        let anon = RequestInfo { headers: &h };
        assert_eq!(auth.handle("/auth/passkey/register-options", &anon, &json!({})).status, 401);

        let login = auth.handle("/auth/login", &anon, &json!({ "key": "k" }));
        let cookie = format!("Cookie: {}", cookie_of(&login));
        let h = headers(&[&cookie]);
        let me = RequestInfo { headers: &h };

        let mut device = FakeAuthenticator::new();

        // Without user verification (no biometric), registration is refused.
        let options = auth.handle("/auth/passkey/register-options", &me, &json!({}));
        assert_eq!(options.body["publicKey"]["rp"]["id"], "box.example.ts.net");
        let reply = auth.handle("/auth/passkey/register", &me, &device.create(&challenge_of(&options), FLAG_UP));
        assert_eq!(reply.status, 400, "{}", reply.body);

        let options = auth.handle("/auth/passkey/register-options", &me, &json!({}));
        let response = device.create(&challenge_of(&options), FLAG_UP | FLAG_UV);
        let reply = auth.handle("/auth/passkey/register", &me, &response);
        assert_eq!(reply.status, 200, "{}", reply.body);
        // A challenge can't be used twice.
        assert_eq!(auth.handle("/auth/passkey/register", &me, &response).status, 400);

        // A new visit with no cookie unlocks with the passkey.
        let options = auth.handle("/auth/passkey/login-options", &anon, &json!({}));
        assert_eq!(options.status, 200);
        let reply = auth.handle("/auth/passkey/login", &anon, &device.get(&challenge_of(&options), ORIGIN));
        assert_eq!(reply.status, 200, "{}", reply.body);
        let cookie = format!("Cookie: {}", cookie_of(&reply));
        let h = headers(&[&cookie]);
        assert_eq!(auth.authenticate(&RequestInfo { headers: &h }).unwrap().method, "session-passkey");

        // A signature from another origin, or a forged one, is refused.
        let options = auth.handle("/auth/passkey/login-options", &anon, &json!({}));
        let reply = auth.handle("/auth/passkey/login", &anon, &device.get(&challenge_of(&options), "https://evil.example"));
        assert_eq!(reply.status, 401);
        let options = auth.handle("/auth/passkey/login-options", &anon, &json!({}));
        let mut forged = device.get(&challenge_of(&options), ORIGIN);
        let other = FakeAuthenticator::new();
        let sig: Signature = other.key.sign(b"something else");
        forged["signature"] = json!(b64url(sig.to_der().as_bytes()));
        assert_eq!(auth.handle("/auth/passkey/login", &anon, &forged).status, 401);

        // Everything survives a restart.
        drop(auth);
        let reopened = Auth::for_tests(true, &dir, "k");
        assert_eq!(reopened.handle("/auth/status", &anon, &json!({})).body["passkeys"], 1);
        assert!(reopened.authenticate(&RequestInfo { headers: &h }).is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rp_id_drops_scheme_and_port() {
        assert_eq!(rp_id_of("https://Box.example:8443").as_deref(), Some("box.example"));
        assert_eq!(rp_id_of("http://localhost:3030").as_deref(), Some("localhost"));
        assert_eq!(rp_id_of("http://[::1]:3030").as_deref(), Some("::1"));
    }
}
