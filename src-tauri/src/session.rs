use security_framework::passwords::{
    delete_generic_password, get_generic_password, set_generic_password,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow};

pub const UPDATE_HANDOFF_ARG: &str = "--update-session-handoff";
const MAX_HANDOFF_BYTES: usize = 256 * 1024;
const ACCOUNT: &str = "webview-session-v1";
const ITEM_NOT_FOUND: i32 = -25300;
const AUTH_FAILED: i32 = -25293;
const INTERACTION_NOT_ALLOWED: i32 = -25308;
const CHANGE_EVENT: &str = "session://changed";
const SECURE_STORAGE_KEYS: [&str; 3] = [
    "__KrSDK_USER_TOKEN__",
    "__KrSDK_USER_INFO__",
    "overseas-pending-role-select",
];

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    fn SecKeychainGetUserInteractionAllowed(state: *mut u8) -> i32;
    fn SecKeychainSetUserInteractionAllowed(state: u8) -> i32;
}

struct SilentKeychainGuard {
    previous: u8,
}

impl SilentKeychainGuard {
    fn enter() -> Self {
        let mut previous = 1u8;
        unsafe {
            let _ = SecKeychainGetUserInteractionAllowed(&mut previous);
            let _ = SecKeychainSetUserInteractionAllowed(0);
        }
        Self { previous }
    }
}

impl Drop for SilentKeychainGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = SecKeychainSetUserInteractionAllowed(self.previous);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum SilentReadError {
    NeedsInteraction,
    Other(i32),
}

fn read_keychain_silent(service: &str) -> Result<Option<Vec<u8>>, SilentReadError> {
    let _guard = SilentKeychainGuard::enter();
    match get_generic_password(service, ACCOUNT) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.code() == ITEM_NOT_FOUND => Ok(None),
        Err(error) if matches!(error.code(), AUTH_FAILED | INTERACTION_NOT_ALLOWED) => {
            Err(SilentReadError::NeedsInteraction)
        }
        Err(error) => Err(SilentReadError::Other(error.code())),
    }
}

fn read_keychain_interactive(service: &str) -> Result<Option<Vec<u8>>, String> {
    match get_generic_password(service, ACCOUNT) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.code() == ITEM_NOT_FOUND => Ok(None),
        Err(error) => Err(format!(
            "Cannot open the app sign-in keychain item (OSStatus {})",
            error.code()
        )),
    }
}

fn replace_keychain_item(service: &str, bytes: &[u8]) -> Result<(), String> {
    // Delete then add so login.keychain-db creates a fresh ACLAuthorizationPartitionID
    // owned by the current binary's code directory hash (SecItemUpdate keeps the old one).
    deletion_result(delete_generic_password(service, ACCOUNT))?;
    set_generic_password(service, ACCOUNT, bytes).map_err(|error| {
        format!(
            "Cannot save app sign-in data in Keychain (OSStatus {})",
            error.code()
        )
    })
}

fn read_with_rehome(
    service: &str,
    rehome_on_auth: bool,
    read_silent: impl Fn(&str) -> Result<Option<Vec<u8>>, SilentReadError>,
    read_interactive: impl Fn(&str) -> Result<Option<Vec<u8>>, String>,
    rehome: impl Fn(&str, &[u8]) -> Result<(), String>,
) -> Result<Option<Vec<u8>>, String> {
    match read_silent(service) {
        Ok(bytes) => Ok(bytes),
        Err(SilentReadError::NeedsInteraction) => {
            let bytes = read_interactive(service)?;
            if rehome_on_auth {
                if let Some(ref data) = bytes {
                    if serde_json::from_slice::<SessionSnapshot>(data).is_ok() {
                        if let Err(error) = rehome(service, data) {
                            eprintln!("Could not re-home app sign-in keychain item: {error}");
                        }
                    }
                }
            }
            Ok(bytes)
        }
        Err(SilentReadError::Other(code)) => Err(format!(
            "Cannot open the app sign-in keychain item (OSStatus {code})"
        )),
    }
}

fn read_keychain(service: &str, rehome_on_auth: bool) -> Result<Option<Vec<u8>>, String> {
    read_with_rehome(
        service,
        rehome_on_auth,
        read_keychain_silent,
        read_keychain_interactive,
        replace_keychain_item,
    )
}

fn stdin_is_pipe() -> bool {
    use std::os::unix::fs::FileTypeExt;
    use std::os::unix::io::FromRawFd;
    let stdin_file = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(0) });
    stdin_file
        .metadata()
        .is_ok_and(|meta| meta.file_type().is_fifo())
}

fn validate_cookie(cookie: &SessionCookie) -> Result<(), String> {
    if cookie.name.is_empty()
        || cookie
            .name
            .bytes()
            .any(|byte| byte <= 0x20 || b"()<>@,;:\\\"/[]?={}".contains(&byte))
        || cookie
            .value
            .bytes()
            .any(|byte| byte < 0x20 || byte == 0x7f || byte == b';')
        || !cookie.path.starts_with('/')
        || cookie.path.bytes().any(|byte| byte < 0x20 || byte == b';')
    {
        return Err("Invalid app session cookie".to_owned());
    }
    if let Some(same_site) = &cookie.same_site {
        if !matches!(same_site.as_str(), "none" | "lax" | "strict")
            || (same_site == "none" && !cookie.secure)
        {
            return Err("Invalid app session cookie SameSite attributes".to_owned());
        }
    }
    Ok(())
}

fn sanitize_handoff_snapshot(bytes: &[u8], now: i64) -> Option<Vec<u8>> {
    if bytes.is_empty() || bytes.len() > MAX_HANDOFF_BYTES {
        return None;
    }
    let mut snapshot = serde_json::from_slice::<SessionSnapshot>(bytes).ok()?;
    for cookie in &snapshot.cookies {
        validate_cookie(cookie).ok()?;
    }
    remove_expired(&mut snapshot, now);
    snapshot.cookies.retain(|cookie| cookie.expires_at.is_some());
    snapshot
        .storage
        .retain(|key, _| SECURE_STORAGE_KEYS.contains(&key.as_str()));
    if snapshot.cookies.is_empty() && snapshot.storage.is_empty() {
        return None;
    }
    snapshot.persistence = SessionPersistence::Keychain;
    let encoded = serde_json::to_vec(&snapshot).ok()?;
    (encoded.len() <= MAX_HANDOFF_BYTES).then_some(encoded)
}

fn read_handoff_from_reader(reader: impl Read, now: i64) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take((MAX_HANDOFF_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    sanitize_handoff_snapshot(&bytes, now)
}

pub fn take_startup_handoff() -> Option<Vec<u8>> {
    let mut has_handoff = false;
    let mut session_only = false;
    for arg in std::env::args().skip(1) {
        if arg == UPDATE_HANDOFF_ARG {
            has_handoff = true;
        } else if arg == "--session-only" {
            session_only = true;
        }
    }
    if !has_handoff || session_only || !stdin_is_pipe() {
        return None;
    }
    read_handoff_from_reader(std::io::stdin().lock(), now_millis())
}

fn migrate_keychain(
    service: &str,
    legacy_service: &str,
    marker: &Path,
    read: impl Fn(&str) -> Result<Option<Vec<u8>>, String>,
    write: impl Fn(&[u8]) -> Result<(), String>,
) -> Result<Option<Vec<u8>>, String> {
    let current = read(service)?;
    if marker.try_exists().map_err(|e| e.to_string())? {
        return Ok(current);
    }
    let bytes = match current {
        Some(bytes) => Some(bytes),
        None => match read(legacy_service)? {
            Some(bytes) => {
                // Validate before copying; never log or write credentials to disk.
                serde_json::from_slice::<SessionSnapshot>(&bytes).map_err(|_| {
                    "Secure sign-in data in the legacy app keychain item is invalid"
                })?;
                write(&bytes)?;
                Some(bytes)
            }
            None => None,
        },
    };
    std::fs::write(marker, b"1\n")
        .map_err(|e| format!("Could not record sign-in migration: {e}"))?;
    Ok(bytes)
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionCookie {
    name: String,
    value: String,
    path: String,
    expires_at: Option<i64>,
    secure: bool,
    same_site: Option<String>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSnapshot {
    revision: u64,
    cookies: Vec<SessionCookie>,
    storage: BTreeMap<String, String>,
    #[serde(default)]
    persistence: SessionPersistence,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum SessionPersistence {
    Memory,
    #[default]
    Keychain,
}

#[derive(Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionMutation {
    SetCookie { cookie: SessionCookie },
    SetStorage { key: String, value: Option<String> },
    ClearStorage,
    #[serde(skip)]
    ResetApp,
}

#[derive(Clone)]
pub struct SessionStore {
    backend: SessionBackend,
    inner: Arc<Mutex<SessionState>>,
}

struct SessionState {
    snapshot: SessionSnapshot,
    resetting: bool,
}

#[derive(Clone)]
enum SessionBackend {
    Memory,
    Keychain { service: Arc<str> },
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn remove_expired(snapshot: &mut SessionSnapshot, now: i64) {
    snapshot
        .cookies
        .retain(|cookie| cookie.expires_at.is_none_or(|expiry| expiry > now));
}

fn apply_mutation(
    snapshot: &mut SessionSnapshot,
    mutation: SessionMutation,
    now: i64,
) -> Result<(), String> {
    remove_expired(snapshot, now);
    match mutation {
        SessionMutation::SetCookie { cookie } => {
            validate_cookie(&cookie)?;
            snapshot
                .cookies
                .retain(|current| current.name != cookie.name || current.path != cookie.path);
            if cookie.expires_at.is_none_or(|expiry| expiry > now) {
                snapshot.cookies.push(cookie);
            }
        }
        SessionMutation::SetStorage { key, value } => {
            if !SECURE_STORAGE_KEYS.contains(&key.as_str()) {
                return Err("This key is not app secure session storage".to_owned());
            }
            if let Some(value) = value {
                snapshot.storage.insert(key, value);
            } else {
                snapshot.storage.remove(&key);
            }
        }
        SessionMutation::ClearStorage => snapshot.storage.clear(),
        SessionMutation::ResetApp => {
            snapshot.cookies.clear();
            snapshot.storage.clear();
        }
    }
    snapshot.revision += 1;
    Ok(())
}

fn transaction(
    current: &mut SessionSnapshot,
    mutation: SessionMutation,
    now: i64,
    persist: impl FnOnce(&SessionSnapshot) -> Result<(), String>,
) -> Result<SessionSnapshot, String> {
    let mut next = current.clone();
    apply_mutation(&mut next, mutation, now)?;
    if next.persistence == SessionPersistence::Keychain {
        let mut durable = next.clone();
        durable.cookies.retain(|cookie| cookie.expires_at.is_some());
        persist(&durable)?;
    }
    *current = next.clone();
    Ok(next)
}

fn persist_snapshot(
    snapshot: &SessionSnapshot,
    write: impl FnOnce(&[u8]) -> Result<(), String>,
    remove: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    if snapshot.cookies.is_empty() && snapshot.storage.is_empty() {
        return remove();
    }
    let bytes =
        serde_json::to_vec(snapshot).map_err(|_| "Cannot serialize app sign-in data".to_owned())?;
    write(&bytes)
}

fn deletion_result(result: Result<(), security_framework::base::Error>) -> Result<(), String> {
    match result {
        Ok(()) => Ok(()),
        Err(error) if error.code() == ITEM_NOT_FOUND => Ok(()),
        Err(error) => Err(format!(
            "Cannot remove empty app sign-in data from Keychain (OSStatus {})",
            error.code()
        )),
    }
}

impl SessionStore {
    pub fn ephemeral() -> Self {
        Self {
            backend: SessionBackend::Memory,
            inner: Arc::new(Mutex::new(SessionState {
                snapshot: SessionSnapshot {
                    persistence: SessionPersistence::Memory,
                    ..SessionSnapshot::default()
                },
                resetting: false,
            })),
        }
    }

    pub fn is_ephemeral(&self) -> bool {
        matches!(&self.backend, SessionBackend::Memory)
    }

    pub fn open_with_handoff(
        identifier: impl Into<String>,
        legacy_identifier: &str,
        marker: &Path,
        handoff: Option<Vec<u8>>,
    ) -> Result<Self, String> {
        let service = format!("{}.session", identifier.into());
        let bytes = if let Some(handoff_bytes) = handoff {
            match replace_keychain_item(&service, &handoff_bytes) {
                Ok(()) => {
                    if !marker.try_exists().unwrap_or(false) {
                        if let Some(parent) = marker.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        let _ = std::fs::write(marker, b"1\n");
                    }
                    Some(handoff_bytes)
                }
                Err(error) => {
                    eprintln!("Could not adopt update session handoff in Keychain: {error}");
                    migrate_keychain(
                        &service,
                        &format!("{legacy_identifier}.session"),
                        marker,
                        |svc| read_keychain(svc, svc == service),
                        |bytes| replace_keychain_item(&service, bytes),
                    )?
                }
            }
        } else {
            migrate_keychain(
                &service,
                &format!("{legacy_identifier}.session"),
                marker,
                |svc| read_keychain(svc, svc == service),
                |bytes| replace_keychain_item(&service, bytes),
            )?
        };
        let mut snapshot = match bytes {
            Some(bytes) => serde_json::from_slice::<SessionSnapshot>(&bytes).map_err(|_| {
                "Secure sign-in data in the app keychain item is invalid".to_owned()
            })?,
            None => SessionSnapshot::default(),
        };
        remove_expired(&mut snapshot, now_millis());
        snapshot
            .storage
            .retain(|key, _| SECURE_STORAGE_KEYS.contains(&key.as_str()));
        snapshot.persistence = SessionPersistence::Keychain;
        Ok(Self {
            backend: SessionBackend::Keychain {
                service: Arc::from(service),
            },
            inner: Arc::new(Mutex::new(SessionState {
                snapshot,
                resetting: false,
            })),
        })
    }

    pub fn durable_handoff_bytes(&self) -> Result<Option<Vec<u8>>, String> {
        if self.is_ephemeral() {
            return Ok(None);
        }
        let mut durable = self
            .inner
            .lock()
            .map_err(|_| "App sign-in session lock failed".to_owned())?
            .snapshot
            .clone();
        remove_expired(&mut durable, now_millis());
        durable.cookies.retain(|cookie| cookie.expires_at.is_some());
        durable
            .storage
            .retain(|key, _| SECURE_STORAGE_KEYS.contains(&key.as_str()));
        if durable.cookies.is_empty() && durable.storage.is_empty() {
            return Ok(None);
        }
        durable.persistence = SessionPersistence::Keychain;
        let bytes = serde_json::to_vec(&durable)
            .map_err(|_| "Cannot serialize app sign-in data".to_owned())?;
        if bytes.len() > MAX_HANDOFF_BYTES {
            return Ok(None);
        }
        Ok(Some(bytes))
    }

    pub fn snapshot(&self) -> Result<SessionSnapshot, String> {
        let mut snapshot = self
            .inner
            .lock()
            .map_err(|_| "App sign-in session lock failed".to_owned())?
            .snapshot
            .clone();
        remove_expired(&mut snapshot, now_millis());
        Ok(snapshot)
    }

    pub fn initialization_script(&self) -> Result<String, String> {
        let snapshot = serde_json::to_string(&self.snapshot()?)
            .map_err(|_| "Cannot initialize the app sign-in session".to_owned())?;
        Ok(include_str!("../../scripts/mac-session.js")
            .replace("__WUWATAPPO_SESSION_SNAPSHOT__", &snapshot))
    }

    fn apply(&self, mutation: SessionMutation) -> Result<SessionSnapshot, String> {
        let mut current = self
            .inner
            .lock()
            .map_err(|_| "App sign-in session lock failed".to_owned())?;
        if current.resetting {
            return Err("App sign-in data is being reset".to_owned());
        }
        let resetting = matches!(mutation, SessionMutation::ResetApp);
        let snapshot =
            transaction(
                &mut current.snapshot,
                mutation,
                now_millis(),
                |snapshot| match &self.backend {
                    SessionBackend::Memory => Ok(()),
                    SessionBackend::Keychain { service } => persist_snapshot(
                        snapshot,
                        |bytes| {
                            set_generic_password(service, ACCOUNT, bytes).map_err(|error| {
                                format!(
                                    "Cannot save app sign-in data in Keychain (OSStatus {})",
                                    error.code()
                                )
                            })
                        },
                        || deletion_result(delete_generic_password(service, ACCOUNT)),
                    ),
                },
            )?;
        current.resetting = resetting;
        Ok(snapshot)
    }

    pub fn clear_for_reset(&self) -> Result<(), String> {
        self.apply(SessionMutation::ResetApp).map(|_| ())
    }
}

fn trusted_window(window: &WebviewWindow) -> bool {
    window.url().is_ok_and(|url| {
        (url.scheme() == "tauri" && url.host_str() == Some("localhost"))
            || (matches!(url.scheme(), "http" | "https")
                && matches!(
                    url.host_str(),
                    Some("localhost" | "127.0.0.1" | "tauri.localhost")
                ))
    })
}

pub(crate) fn require_app_window(window: &WebviewWindow) -> Result<(), String> {
    if trusted_window(window) {
        Ok(())
    } else {
        Err("App sign-in data is only available to local app windows".to_owned())
    }
}

#[tauri::command]
pub fn session_snapshot(
    window: WebviewWindow,
    store: State<'_, SessionStore>,
) -> Result<SessionSnapshot, String> {
    require_app_window(&window)?;
    store.snapshot()
}

#[tauri::command]
pub async fn session_apply(
    app: AppHandle,
    window: WebviewWindow,
    store: State<'_, SessionStore>,
    mutation: SessionMutation,
) -> Result<SessionSnapshot, String> {
    require_app_window(&window)?;
    let store = store.inner().clone();
    let snapshot = tauri::async_runtime::spawn_blocking(move || store.apply(mutation))
        .await
        .map_err(|_| "App sign-in keychain worker failed".to_owned())??;
    for window in app
        .webview_windows()
        .values()
        .filter(|window| trusted_window(window))
    {
        window.emit(CHANGE_EVENT, &snapshot).map_err(|_| {
            "App sign-in data was saved but could not be synchronized to an app window".to_owned()
        })?;
    }
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[test]
    fn identity_keychain_migration_is_once_only_and_preserves_logout() {
        let root =
            std::env::temp_dir().join(format!("wuwa-keychain-migration-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let marker = root.join("done");
        let legacy = serde_json::to_vec(&SessionSnapshot::default()).unwrap();
        let current = RefCell::new(None::<Vec<u8>>);
        let read = |service: &str| {
            Ok(if service == "new" {
                current.borrow().clone()
            } else {
                Some(legacy.clone())
            })
        };
        let write = |bytes: &[u8]| {
            *current.borrow_mut() = Some(bytes.to_vec());
            Ok(())
        };
        assert_eq!(
            migrate_keychain("new", "old", &marker, read, write).unwrap(),
            Some(legacy.clone())
        );
        *current.borrow_mut() = None; // Logout deletes the new Keychain item.
        assert_eq!(
            migrate_keychain("new", "old", &marker, read, write).unwrap(),
            None
        );
        assert!(current.borrow().is_none());
        std::fs::remove_file(&marker).unwrap();
        let denied = |_: &[u8]| Err("synthetic migration denied".into());
        assert!(migrate_keychain("new", "old", &marker, read, denied).is_err());
        assert!(!marker.exists());
        assert!(current.borrow().is_none());
        let corrupt = |service: &str| {
            Ok(if service == "new" {
                None
            } else {
                Some(b"{invalid".to_vec())
            })
        };
        assert!(migrate_keychain("new", "old", &marker, corrupt, write).is_err());
        assert!(!marker.exists());
        *current.borrow_mut() = Some(legacy.clone());
        assert_eq!(
            migrate_keychain("new", "old", &marker, read, |_| panic!(
                "Existing login must not be replaced"
            ))
            .unwrap(),
            Some(legacy)
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[derive(Default)]
    struct MockKeychain {
        value: RefCell<Option<Vec<u8>>>,
        writes: Cell<usize>,
        deletes: Cell<usize>,
        delete_error: bool,
    }

    impl MockKeychain {
        fn persist(&self, snapshot: &SessionSnapshot) -> Result<(), String> {
            persist_snapshot(
                snapshot,
                |bytes| {
                    self.writes.set(self.writes.get() + 1);
                    *self.value.borrow_mut() = Some(bytes.to_vec());
                    Ok(())
                },
                || {
                    self.deletes.set(self.deletes.get() + 1);
                    if self.delete_error {
                        return Err("synthetic Keychain deletion denied".to_owned());
                    }
                    *self.value.borrow_mut() = None;
                    Ok(())
                },
            )
        }
    }

    fn cookie(expiry: Option<i64>) -> SessionCookie {
        SessionCookie {
            name: "kuro_infoToken".to_owned(),
            value: "synthetic-test-value".to_owned(),
            path: "/".to_owned(),
            expires_at: expiry,
            secure: true,
            same_site: Some("none".to_owned()),
        }
    }

    #[test]
    fn persists_cookie_attributes_and_expires_without_revealing_values() {
        let mut state = SessionSnapshot::default();
        transaction(
            &mut state,
            SessionMutation::SetCookie {
                cookie: cookie(Some(2000)),
            },
            1000,
            |saved| {
                assert_eq!(saved.cookies, vec![cookie(Some(2000))]);
                Ok(())
            },
        )
        .unwrap();
        remove_expired(&mut state, 2000);
        assert!(state.cookies.is_empty());
    }

    #[test]
    fn a_keychain_failure_does_not_commit_memory_state() {
        let mut state = SessionSnapshot::default();
        let result = transaction(
            &mut state,
            SessionMutation::SetCookie {
                cookie: cookie(Some(2000)),
            },
            1000,
            |_| Err("locked".to_owned()),
        );
        assert!(result.is_err());
        assert!(state.cookies.is_empty());
        assert_eq!(state.revision, 0);
    }

    #[test]
    fn session_cookies_are_not_written_to_keychain() {
        let mut state = SessionSnapshot::default();
        transaction(
            &mut state,
            SessionMutation::SetCookie {
                cookie: cookie(None),
            },
            1000,
            |saved| {
                assert!(saved.cookies.is_empty());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(state.cookies.len(), 1);
    }

    #[test]
    fn expired_cookie_deletes_only_the_matching_path() {
        let mut state = SessionSnapshot::default();
        let mut nested = cookie(Some(3000));
        nested.path = "/panel".to_owned();
        apply_mutation(
            &mut state,
            SessionMutation::SetCookie {
                cookie: cookie(Some(3000)),
            },
            1000,
        )
        .unwrap();
        apply_mutation(
            &mut state,
            SessionMutation::SetCookie {
                cookie: nested.clone(),
            },
            1000,
        )
        .unwrap();
        apply_mutation(
            &mut state,
            SessionMutation::SetCookie {
                cookie: cookie(Some(500)),
            },
            1000,
        )
        .unwrap();
        assert_eq!(state.cookies, vec![nested]);
    }

    #[test]
    fn secure_storage_rejects_unknown_keys_and_removes_known_credentials() {
        let mut state = SessionSnapshot::default();
        assert!(apply_mutation(
            &mut state,
            SessionMutation::SetStorage {
                key: "settings".to_owned(),
                value: Some("x".to_owned())
            },
            1000
        )
        .is_err());
        let key = SECURE_STORAGE_KEYS[0].to_owned();
        apply_mutation(
            &mut state,
            SessionMutation::SetStorage {
                key: key.clone(),
                value: Some("synthetic".to_owned()),
            },
            1000,
        )
        .unwrap();
        apply_mutation(
            &mut state,
            SessionMutation::SetStorage { key, value: None },
            1000,
        )
        .unwrap();
        assert!(state.storage.is_empty());
    }

    #[test]
    fn deleting_the_last_persistent_cookie_removes_the_keychain_item() {
        let keychain = MockKeychain::default();
        let mut state = SessionSnapshot::default();
        transaction(
            &mut state,
            SessionMutation::SetCookie {
                cookie: cookie(Some(2000)),
            },
            1000,
            |saved| keychain.persist(saved),
        )
        .unwrap();
        assert!(keychain.value.borrow().is_some());
        transaction(
            &mut state,
            SessionMutation::SetCookie {
                cookie: cookie(Some(500)),
            },
            1000,
            |saved| keychain.persist(saved),
        )
        .unwrap();
        assert!(state.cookies.is_empty());
        assert!(keychain.value.borrow().is_none());
        assert_eq!(keychain.writes.get(), 1);
        assert_eq!(keychain.deletes.get(), 1);
    }

    #[test]
    fn clearing_last_secure_storage_removes_item_but_preserves_session_only_cookies() {
        let keychain = MockKeychain::default();
        let mut state = SessionSnapshot {
            revision: 4,
            cookies: vec![cookie(None)],
            storage: BTreeMap::from([(SECURE_STORAGE_KEYS[0].to_owned(), "synthetic".to_owned())]),
            ..SessionSnapshot::default()
        };
        transaction(&mut state, SessionMutation::ClearStorage, 1000, |saved| {
            keychain.persist(saved)
        })
        .unwrap();
        assert_eq!(state.cookies, vec![cookie(None)]);
        assert!(state.storage.is_empty());
        assert!(keychain.value.borrow().is_none());
        assert_eq!(keychain.writes.get(), 0);
        assert_eq!(keychain.deletes.get(), 1);
    }

    #[test]
    fn a_keychain_deletion_failure_does_not_commit_logout_state() {
        let original = cookie(Some(2000));
        let mut state = SessionSnapshot {
            revision: 7,
            cookies: vec![original.clone()],
            storage: BTreeMap::new(),
            ..SessionSnapshot::default()
        };
        let persisted = serde_json::to_vec(&state).unwrap();
        let keychain = MockKeychain {
            value: RefCell::new(Some(persisted.clone())),
            delete_error: true,
            ..MockKeychain::default()
        };
        let error = transaction(
            &mut state,
            SessionMutation::SetCookie {
                cookie: cookie(Some(500)),
            },
            1000,
            |saved| keychain.persist(saved),
        )
        .err()
        .unwrap();
        assert_eq!(error, "synthetic Keychain deletion denied");
        assert_eq!(state.cookies, vec![original]);
        assert_eq!(state.revision, 7);
        assert_eq!(keychain.deletes.get(), 1);
        assert_eq!(
            keychain.value.borrow().as_deref(),
            Some(persisted.as_slice())
        );
    }

    #[test]
    fn any_remaining_secure_storage_keeps_the_keychain_item() {
        let keychain = MockKeychain::default();
        let state = SessionSnapshot {
            storage: BTreeMap::from([(
                SECURE_STORAGE_KEYS[1].to_owned(),
                "synthetic-sdk-profile".to_owned(),
            )]),
            ..SessionSnapshot::default()
        };
        keychain.persist(&state).unwrap();
        assert!(keychain.value.borrow().is_some());
        assert_eq!(keychain.writes.get(), 1);
        assert_eq!(keychain.deletes.get(), 0);
    }

    #[test]
    fn deleting_an_absent_item_succeeds_but_other_os_errors_remain_explicit() {
        assert!(
            deletion_result(Err(security_framework::base::Error::from_code(
                ITEM_NOT_FOUND
            )))
            .is_ok()
        );
        let error = deletion_result(Err(security_framework::base::Error::from_code(-25293)))
            .err()
            .unwrap();
        assert!(error.contains("OSStatus -25293"));
    }

    #[test]
    fn memory_mode_never_invokes_the_persistence_backend() {
        let calls = Cell::new(0);
        let mut state = SessionSnapshot {
            persistence: SessionPersistence::Memory,
            ..SessionSnapshot::default()
        };
        let mutations = vec![
            SessionMutation::SetCookie {
                cookie: cookie(Some(2000)),
            },
            SessionMutation::SetCookie {
                cookie: cookie(None),
            },
            SessionMutation::SetStorage {
                key: SECURE_STORAGE_KEYS[0].to_owned(),
                value: Some("synthetic-sdk-token".to_owned()),
            },
            SessionMutation::SetStorage {
                key: SECURE_STORAGE_KEYS[1].to_owned(),
                value: Some("synthetic-sdk-profile".to_owned()),
            },
            SessionMutation::SetStorage {
                key: SECURE_STORAGE_KEYS[2].to_owned(),
                value: Some("synthetic-role-selection".to_owned()),
            },
            SessionMutation::SetCookie {
                cookie: cookie(Some(500)),
            },
            SessionMutation::ClearStorage,
        ];
        for mutation in mutations {
            transaction(&mut state, mutation, 1000, |_| {
                calls.set(calls.get() + 1);
                Err("No persistence API is authorized".to_owned())
            })
            .unwrap();
        }
        assert_eq!(calls.get(), 0);
        assert_eq!(state.revision, 7);
        assert!(state.cookies.is_empty());
        assert!(state.storage.is_empty());
        assert_eq!(state.persistence, SessionPersistence::Memory);
    }

    #[test]
    fn ephemeral_stores_share_memory_with_clones_and_restart_empty() {
        let store = SessionStore::ephemeral();
        assert!(store.is_ephemeral());
        let mut value = cookie(Some(now_millis() + 60000));
        value.value = "synthetic-memory-cookie".to_owned();
        store
            .apply(SessionMutation::SetCookie {
                cookie: value.clone(),
            })
            .unwrap();
        store
            .apply(SessionMutation::SetStorage {
                key: SECURE_STORAGE_KEYS[0].to_owned(),
                value: Some("synthetic-memory-sdk-token".to_owned()),
            })
            .unwrap();
        let other_window = store.clone().snapshot().unwrap();
        assert_eq!(other_window.cookies, vec![value]);
        assert_eq!(
            other_window.storage.get(SECURE_STORAGE_KEYS[0]).unwrap(),
            "synthetic-memory-sdk-token"
        );
        assert_eq!(other_window.revision, 2);
        assert_eq!(other_window.persistence, SessionPersistence::Memory);
        let restart = SessionStore::ephemeral().snapshot().unwrap();
        assert!(restart.cookies.is_empty());
        assert!(restart.storage.is_empty());
        assert_eq!(restart.revision, 0);
        assert_eq!(restart.persistence, SessionPersistence::Memory);
    }

    #[test]
    fn native_app_reset_clears_local_sign_in_and_rejects_late_window_writes() {
        let store = SessionStore::ephemeral();
        let cookie = SessionMutation::SetCookie {
            cookie: cookie(Some(now_millis() + 60000)),
        };
        store.apply(cookie.clone()).unwrap();
        store
            .apply(SessionMutation::SetStorage {
                key: SECURE_STORAGE_KEYS[0].into(),
                value: Some("synthetic-token".into()),
            })
            .unwrap();
        store.clear_for_reset().unwrap();
        let snapshot = store.snapshot().unwrap();
        assert!(snapshot.cookies.is_empty());
        assert!(snapshot.storage.is_empty());
        assert!(store.clone().apply(cookie).is_err());
        assert!(serde_json::from_str::<SessionMutation>(r#"{"kind":"reset_app"}"#).is_err());
    }

    #[test]
    fn legacy_snapshots_remain_keychain_mode_and_new_snapshots_expose_explicit_mode() {
        let legacy: SessionSnapshot =
            serde_json::from_str(r#"{"revision":3,"cookies":[],"storage":{}}"#).unwrap();
        assert_eq!(legacy.persistence, SessionPersistence::Keychain);
        let store = SessionStore::ephemeral();
        let encoded = serde_json::to_value(store.snapshot().unwrap()).unwrap();
        assert_eq!(encoded["persistence"], "memory");
        assert!(store
            .initialization_script()
            .unwrap()
            .contains("\"persistence\":\"memory\""));
    }

    #[test]
    fn keychain_read_rehomes_once_after_interactive_authorization_and_skips_when_already_owned() {
        let valid = serde_json::to_vec(&SessionSnapshot {
            revision: 2,
            cookies: vec![cookie(Some(9_000))],
            storage: BTreeMap::from([(SECURE_STORAGE_KEYS[0].into(), "synthetic-token".into())]),
            persistence: SessionPersistence::Keychain,
        })
        .unwrap();

        // Already owned by current cdhash: silent read succeeds, never prompts or re-homes.
        let interactive_calls = Cell::new(0usize);
        let rehome_calls = Cell::new(0usize);
        let out = read_with_rehome(
            "svc",
            true,
            |_| Ok(Some(valid.clone())),
            |_| {
                interactive_calls.set(interactive_calls.get() + 1);
                Ok(None)
            },
            |_, _| {
                rehome_calls.set(rehome_calls.get() + 1);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(out, Some(valid.clone()));
        assert_eq!(interactive_calls.get(), 0);
        assert_eq!(rehome_calls.get(), 0);

        // Owned by older cdhash: silent read returns NeedsInteraction -> prompts once -> re-homes!
        let rehomed = RefCell::new(None);
        let out = read_with_rehome(
            "svc",
            true,
            |_| Err(SilentReadError::NeedsInteraction),
            |_| {
                interactive_calls.set(interactive_calls.get() + 1);
                Ok(Some(valid.clone()))
            },
            |svc, bytes| {
                rehome_calls.set(rehome_calls.get() + 1);
                *rehomed.borrow_mut() = Some((svc.to_owned(), bytes.to_vec()));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(out, Some(valid.clone()));
        assert_eq!(interactive_calls.get(), 1);
        assert_eq!(rehome_calls.get(), 1);
        assert_eq!(rehomed.borrow().as_ref().unwrap().0, "svc");

        // Legacy service reads do not re-home the legacy item.
        let legacy_rehome = Cell::new(0usize);
        let _ = read_with_rehome(
            "legacy",
            false,
            |_| Err(SilentReadError::NeedsInteraction),
            |_| Ok(Some(valid.clone())),
            |_, _| {
                legacy_rehome.set(legacy_rehome.get() + 1);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(legacy_rehome.get(), 0);

        // Corrupt bytes never trigger delete+rehome.
        let corrupt_rehome = Cell::new(0usize);
        let _ = read_with_rehome(
            "svc",
            true,
            |_| Err(SilentReadError::NeedsInteraction),
            |_| Ok(Some(b"not-json".to_vec())),
            |_, _| {
                corrupt_rehome.set(corrupt_rehome.get() + 1);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(corrupt_rehome.get(), 0);
    }

    #[test]
    fn update_handoff_sanitizes_valid_payloads_and_rejects_empty_invalid_or_oversized_inputs() {
        let now = 5_000i64;
        let snapshot = SessionSnapshot {
            revision: 4,
            cookies: vec![
                cookie(Some(now + 10_000)), // valid durable
                cookie(Some(now - 10)),     // expired -> dropped
                cookie(None),               // session-only -> dropped
            ],
            storage: BTreeMap::from([
                (SECURE_STORAGE_KEYS[0].into(), "synthetic-token".into()),
                ("disallowed_key".into(), "drop-me".into()),
            ]),
            persistence: SessionPersistence::Memory,
        };
        let encoded = serde_json::to_vec(&snapshot).unwrap();
        let sanitized = read_handoff_from_reader(encoded.as_slice(), now).unwrap();
        let decoded: SessionSnapshot = serde_json::from_slice(&sanitized).unwrap();
        assert_eq!(decoded.cookies.len(), 1);
        assert_eq!(decoded.cookies[0].expires_at, Some(now + 10_000));
        assert_eq!(decoded.storage.len(), 1);
        assert_eq!(
            decoded.storage.get(SECURE_STORAGE_KEYS[0]).map(String::as_str),
            Some("synthetic-token")
        );
        assert_eq!(decoded.persistence, SessionPersistence::Keychain);

        // Rejects empty, malformed, disallowed cookies, or oversized payloads.
        assert!(read_handoff_from_reader(&b""[..], now).is_none());
        assert!(read_handoff_from_reader(&b"{bad"[..], now).is_none());
        let empty = serde_json::to_vec(&SessionSnapshot::default()).unwrap();
        assert!(read_handoff_from_reader(empty.as_slice(), now).is_none());
        let bad_cookie = serde_json::to_vec(&SessionSnapshot {
            cookies: vec![SessionCookie {
                name: "bad;name".into(),
                ..cookie(Some(now + 10_000))
            }],
            ..SessionSnapshot::default()
        })
        .unwrap();
        assert!(read_handoff_from_reader(bad_cookie.as_slice(), now).is_none());
        let huge = vec![b' '; MAX_HANDOFF_BYTES + 16];
        assert!(read_handoff_from_reader(huge.as_slice(), now).is_none());

        // Ephemeral store never produces durable handoff bytes.
        let ephemeral = SessionStore::ephemeral();
        assert!(ephemeral.durable_handoff_bytes().unwrap().is_none());
    }
}
