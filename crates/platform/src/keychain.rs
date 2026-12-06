//! Token storage (§8.2): Windows Credential Manager or the Secret Service.
//! If neither is available the token lives in memory for the session only.

const SERVICE: &str = "gh-rustop";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreKind {
    Keychain,
    /// No Secret Service: kept in memory only, and a banner explains why.
    MemoryOnly,
}

pub fn store_kind() -> StoreKind {
    match keyring::Entry::store_status() {
        Ok(()) => StoreKind::Keychain,
        Err(_) => StoreKind::MemoryOnly,
    }
}

/// `account` is "<endpoint>|<login>", so more accounts fit later (§8.1).
pub fn save_token(account: &str, token: &str) -> Result<(), String> {
    let e = keyring::Entry::new(SERVICE, account).map_err(|e| e.to_string())?;
    e.set_password(token).map_err(|e| e.to_string())
}

pub fn load_token(account: &str) -> Option<String> {
    try_load_token(account).ok().flatten()
}

pub fn try_load_token(account: &str) -> Result<Option<String>, String> {
    let e = keyring::Entry::new(SERVICE, account).map_err(|e| e.to_string())?;
    match e.get_password() {
        Ok(pw) => Ok(Some(pw)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

pub fn delete_token(account: &str) -> Result<(), String> {
    let e = keyring::Entry::new(SERVICE, account).map_err(|e| e.to_string())?;
    match e.delete_credential() {
        Ok(()) => Ok(()),
        Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}
