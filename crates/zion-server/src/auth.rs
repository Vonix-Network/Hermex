//! Owner accounts and browser sessions.
//!
//! Three ways to authenticate, in the order a real deployment needs them:
//!
//! 1. **First-run setup.** No account file means the console is unclaimed. The
//!    first browser to open it may set a username and password, once. After that
//!    the setup route refuses, so a later visitor cannot claim the deployment.
//! 2. **Browser session.** A correct username and password mints a session
//!    cookie. The cookie is a random 256-bit value; only its SHA-256 is stored,
//!    so a stolen account file does not hand over live sessions.
//! 3. **Bot token.** A pre-shared bearer token still works, for automation and
//!    scripts. It is separate from the account so rotating one does not break the
//!    other.
//!
//! Passwords are stored as PBKDF2-HMAC-SHA256 with a per-account random salt and
//! a high iteration count. Comparison is constant-time. Nothing here ever logs,
//! returns, or stores a plaintext password.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ring::pbkdf2;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};

/// PBKDF2 rounds. Chosen so a single verification stays well under a second on
/// modest hardware while making an offline dictionary attack expensive.
const PBKDF2_ROUNDS: u32 = 210_000;
/// Salt and derived-key length in bytes.
const SALT_LEN: usize = 16;
const KEY_LEN: usize = 32;
/// Session lifetime. Long enough to be usable, short enough to expire.
const SESSION_TTL_S: u64 = 60 * 60 * 12;
/// Bounded so a flood of logins cannot grow memory without limit.
const MAX_SESSIONS: usize = 64;
const MAX_USERNAME_CHARS: usize = 64;
const MIN_PASSWORD_CHARS: usize = 10;
const MAX_PASSWORD_CHARS: usize = 256;

fn now_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn random_hex(bytes: usize) -> Option<String> {
    let mut buf = vec![0u8; bytes];
    SystemRandom::new().fill(&mut buf).ok()?;
    Some(buf.iter().map(|b| format!("{b:02x}")).collect())
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

/// Derive the stored verifier for a password.
fn derive(password: &str, salt: &[u8]) -> [u8; KEY_LEN] {
    let mut out = [0u8; KEY_LEN];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        std::num::NonZeroU32::new(PBKDF2_ROUNDS).expect("rounds are non-zero"),
        salt,
        password.as_bytes(),
        &mut out,
    );
    out
}

/// Constant-time comparison, so a wrong password does not leak its prefix.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// The on-disk account record. No plaintext, no session values.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Account {
    username: String,
    salt_hex: String,
    verifier_hex: String,
    rounds: u32,
    created_s: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AccountFile {
    version: u32,
    account: Account,
}

/// One live browser session. Only the hash of the cookie is kept.
#[derive(Debug, Clone)]
struct Session {
    username: String,
    created_s: u64,
    expires_s: u64,
}

/// Why an authentication attempt failed. Deliberately coarse: a caller learns
/// that the credentials were rejected, not whether the username exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    /// The deployment has no account yet; the caller should run setup.
    SetupRequired,
    /// An account already exists, so setup is closed.
    AlreadyClaimed,
    /// Username or password was rejected.
    Rejected,
    /// The password does not meet the minimum policy.
    WeakPassword { min: usize },
    /// The username is unusable.
    InvalidUsername,
    /// No such session, or it expired.
    NoSession,
    /// The store could not be read or written.
    Storage(String),
}

impl AuthError {
    /// A stable code the UI can branch on.
    pub fn code(&self) -> &'static str {
        match self {
            Self::SetupRequired => "setup_required",
            Self::AlreadyClaimed => "already_claimed",
            Self::Rejected => "credentials_rejected",
            Self::WeakPassword { .. } => "weak_password",
            Self::InvalidUsername => "invalid_username",
            Self::NoSession => "no_session",
            Self::Storage(_) => "auth_storage_error",
        }
    }

    /// A message safe to show a user. Never includes the submitted value.
    pub fn message(&self) -> String {
        match self {
            Self::SetupRequired => "this deployment has no owner account yet".into(),
            Self::AlreadyClaimed => "an owner account already exists; setup is closed".into(),
            Self::Rejected => "username or password is incorrect".into(),
            Self::WeakPassword { min } => {
                format!("the password must be at least {min} characters")
            }
            Self::InvalidUsername => {
                "the username must be 1-64 characters and contain no control characters".into()
            }
            Self::NoSession => "sign in to continue".into(),
            Self::Storage(detail) => format!("the account store could not be used: {detail}"),
        }
    }
}

/// Accounts plus live sessions.
pub struct AuthStore {
    path: Option<PathBuf>,
    state: Mutex<State>,
}

struct State {
    account: Option<Account>,
    sessions: HashMap<String, Session>,
}

impl AuthStore {
    /// Open the store at `path`. A missing file is a valid state: the
    /// deployment is simply unclaimed.
    pub fn open(path: Option<PathBuf>) -> Self {
        let account = path.as_deref().and_then(read_account);
        Self {
            path,
            state: Mutex::new(State {
                account,
                sessions: HashMap::new(),
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Whether an owner account exists. The UI uses this to choose between the
    /// setup form and the sign-in form.
    pub fn is_claimed(&self) -> bool {
        self.lock().account.is_some()
    }

    /// Create the owner account. Refuses if one already exists, so the first
    /// caller claims the deployment and nobody after them can.
    pub fn setup(&self, username: &str, password: &str) -> Result<(), AuthError> {
        let username = username.trim();
        if username.is_empty()
            || username.chars().count() > MAX_USERNAME_CHARS
            || username.chars().any(|c| c.is_control())
        {
            return Err(AuthError::InvalidUsername);
        }
        if password.chars().count() < MIN_PASSWORD_CHARS {
            return Err(AuthError::WeakPassword {
                min: MIN_PASSWORD_CHARS,
            });
        }
        if password.chars().count() > MAX_PASSWORD_CHARS {
            return Err(AuthError::WeakPassword {
                min: MIN_PASSWORD_CHARS,
            });
        }

        let mut state = self.lock();
        if state.account.is_some() {
            return Err(AuthError::AlreadyClaimed);
        }

        let salt_hex = random_hex(SALT_LEN)
            .ok_or_else(|| AuthError::Storage("the system random source is unavailable".into()))?;
        let salt = hex_decode(&salt_hex)
            .ok_or_else(|| AuthError::Storage("salt encoding failed".into()))?;
        let verifier = derive(password, &salt);

        let account = Account {
            username: username.to_string(),
            salt_hex,
            verifier_hex: hex_encode(&verifier),
            rounds: PBKDF2_ROUNDS,
            created_s: now_s(),
        };

        if let Some(path) = self.path.as_deref() {
            write_account(path, &account)?;
        }
        state.account = Some(account);
        Ok(())
    }

    /// Verify a username and password, minting a session on success.
    ///
    /// The failure path still performs the derivation, so a wrong username does
    /// not answer faster than a wrong password.
    pub fn login(&self, username: &str, password: &str) -> Result<String, AuthError> {
        let (stored, salt, verifier) = {
            let state = self.lock();
            match state.account.as_ref() {
                Some(account) => (
                    account.clone(),
                    hex_decode(&account.salt_hex)
                        .ok_or_else(|| AuthError::Storage("salt is corrupt".into()))?,
                    hex_decode(&account.verifier_hex)
                        .ok_or_else(|| AuthError::Storage("verifier is corrupt".into()))?,
                ),
                None => return Err(AuthError::SetupRequired),
            }
        };

        let candidate = derive(password, &salt);
        let username_ok = constant_time_eq(
            stored.username.trim().to_lowercase().as_bytes(),
            username.trim().to_lowercase().as_bytes(),
        );
        let password_ok = constant_time_eq(&candidate, &verifier);
        if !(username_ok && password_ok) {
            return Err(AuthError::Rejected);
        }

        let token = random_hex(32)
            .ok_or_else(|| AuthError::Storage("the system random source is unavailable".into()))?;
        let token_hash =
            hex_encode(ring::digest::digest(&ring::digest::SHA256, token.as_bytes()).as_ref());
        let now = now_s();

        let mut state = self.lock();
        // Expire first, then bound the table, so a flood cannot grow it.
        state.sessions.retain(|_, s| s.expires_s > now);
        if state.sessions.len() >= MAX_SESSIONS {
            if let Some(oldest) = state
                .sessions
                .iter()
                .min_by_key(|(_, s)| s.created_s)
                .map(|(k, _)| k.clone())
            {
                state.sessions.remove(&oldest);
            }
        }
        state.sessions.insert(
            token_hash,
            Session {
                username: stored.username.clone(),
                created_s: now,
                expires_s: now.saturating_add(SESSION_TTL_S),
            },
        );
        Ok(token)
    }

    /// Resolve a session cookie to its username.
    pub fn verify_session(&self, token: &str) -> Result<String, AuthError> {
        let token_hash =
            hex_encode(ring::digest::digest(&ring::digest::SHA256, token.as_bytes()).as_ref());
        let now = now_s();
        let mut state = self.lock();
        state.sessions.retain(|_, s| s.expires_s > now);
        match state.sessions.get(&token_hash) {
            Some(session) => Ok(session.username.clone()),
            None => Err(AuthError::NoSession),
        }
    }

    /// Drop one session. Used by sign-out.
    pub fn logout(&self, token: &str) -> bool {
        let token_hash =
            hex_encode(ring::digest::digest(&ring::digest::SHA256, token.as_bytes()).as_ref());
        self.lock().sessions.remove(&token_hash).is_some()
    }

    /// Live session count, for diagnostics. Never returns tokens.
    pub fn session_count(&self) -> usize {
        let now = now_s();
        self.lock()
            .sessions
            .values()
            .filter(|s| s.expires_s > now)
            .count()
    }

    /// The owner username, for display. Never the password or verifier.
    pub fn username(&self) -> Option<String> {
        self.lock().account.as_ref().map(|a| a.username.clone())
    }
}

fn read_account(path: &Path) -> Option<Account> {
    let text = std::fs::read_to_string(path).ok()?;
    let parsed: AccountFile = serde_json::from_str(&text).ok()?;
    if parsed.version != 1 {
        return None;
    }
    Some(parsed.account)
}

fn write_account(path: &Path, account: &Account) -> Result<(), AuthError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            AuthError::Storage(format!("cannot create the account directory: {error}"))
        })?;
    }
    let body = serde_json::to_string_pretty(&AccountFile {
        version: 1,
        account: account.clone(),
    })
    .map_err(|error| AuthError::Storage(format!("cannot serialise the account: {error}")))?;

    // Write to a sibling then rename, so a crash cannot leave a half file.
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, body)
        .map_err(|error| AuthError::Storage(format!("cannot write the account: {error}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&temp, path)
        .map_err(|error| AuthError::Storage(format!("cannot install the account: {error}")))?;
    Ok(())
}

/// The cookie name the browser session uses.
pub const SESSION_COOKIE: &str = "venix_session";

/// Session lifetime, so the cookie and the store agree.
pub fn session_ttl() -> Duration {
    Duration::from_secs(SESSION_TTL_S)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> AuthStore {
        AuthStore::open(None)
    }

    #[test]
    fn setup_claims_once_and_then_refuses() {
        let store = store();
        assert!(!store.is_claimed());
        assert_eq!(store.setup("owner", "correct horse"), Ok(()));
        assert!(store.is_claimed());
        assert_eq!(
            store.setup("intruder", "another password"),
            Err(AuthError::AlreadyClaimed)
        );
        assert_eq!(store.username().as_deref(), Some("owner"));
    }

    #[test]
    fn a_short_password_is_refused() {
        let store = store();
        assert_eq!(
            store.setup("owner", "short"),
            Err(AuthError::WeakPassword {
                min: MIN_PASSWORD_CHARS
            })
        );
        assert!(!store.is_claimed());
    }

    #[test]
    fn login_accepts_the_right_password_and_rejects_the_rest() {
        let store = store();
        store.setup("owner", "correct horse battery").unwrap();

        let token = store
            .login("owner", "correct horse battery")
            .expect("login");
        assert_eq!(store.verify_session(&token).as_deref(), Ok("owner"));

        // Username is case-insensitive; the password is not.
        assert!(store.login("OWNER", "correct horse battery").is_ok());
        assert_eq!(
            store.login("owner", "correct horse batterY"),
            Err(AuthError::Rejected)
        );
        assert_eq!(
            store.login("someone", "correct horse battery"),
            Err(AuthError::Rejected)
        );
        assert_eq!(store.login("owner", ""), Err(AuthError::Rejected));
    }

    #[test]
    fn login_before_setup_reports_setup_required() {
        let store = store();
        assert_eq!(
            store.login("owner", "whatever"),
            Err(AuthError::SetupRequired)
        );
    }

    #[test]
    fn a_session_does_not_survive_logout() {
        let store = store();
        store.setup("owner", "correct horse battery").unwrap();
        let token = store.login("owner", "correct horse battery").unwrap();
        assert!(store.verify_session(&token).is_ok());
        assert!(store.logout(&token));
        assert_eq!(store.verify_session(&token), Err(AuthError::NoSession));
        assert!(!store.logout(&token));
    }

    #[test]
    fn a_forged_session_value_is_refused() {
        let store = store();
        store.setup("owner", "correct horse battery").unwrap();
        for forged in ["", "deadbeef", &"a".repeat(64)] {
            assert_eq!(store.verify_session(forged), Err(AuthError::NoSession));
        }
    }

    #[test]
    fn the_account_file_holds_no_plaintext_password() {
        let dir = std::env::temp_dir().join(format!("venix_auth_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("account.json");
        let store = AuthStore::open(Some(path.clone()));
        let secret = "correct horse battery";
        store.setup("owner", secret).unwrap();

        let raw = std::fs::read_to_string(&path).expect("account file");
        assert!(!raw.contains(secret), "plaintext password on disk: {raw}");
        assert!(raw.contains("salt_hex"));
        assert!(raw.contains("verifier_hex"));

        // A fresh store reading that file authenticates the same credentials.
        let reopened = AuthStore::open(Some(path.clone()));
        assert!(reopened.is_claimed());
        assert!(reopened.login("owner", secret).is_ok());
        assert_eq!(
            reopened.login("owner", "wrong password here"),
            Err(AuthError::Rejected)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_accounts_with_the_same_password_get_different_verifiers() {
        // A per-account salt means the stored verifier is not a shared constant.
        let a = store();
        let b = store();
        a.setup("owner", "correct horse battery").unwrap();
        b.setup("owner", "correct horse battery").unwrap();
        let va = a.lock().account.as_ref().unwrap().verifier_hex.clone();
        let vb = b.lock().account.as_ref().unwrap().verifier_hex.clone();
        assert_ne!(va, vb, "the salt is not per-account");
    }
}
