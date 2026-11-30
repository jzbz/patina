//! Passwords kept in the system's own store rather than in Patina's
//! settings: the Secret Service on Linux (GNOME Keyring, KWallet), the
//! Keychain on macOS, Credential Manager on Windows. Calls can block, and
//! the store may ask to be unlocked, so they belong on a thread other than
//! the interface's.

use std::sync::Mutex;

/// What the store is called where Patina mentions it.
pub const STORE_NAME: &str = if cfg!(target_os = "macos") {
    "the Keychain"
} else if cfg!(windows) {
    "Credential Manager"
} else {
    "your keyring"
};

/// One-time initializer that retries after transient failures instead of
/// caching the first error forever.
struct StoreInit(Mutex<bool>);

impl StoreInit {
    const fn new() -> Self {
        Self(Mutex::new(false))
    }

    fn ensure(&self, init: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
        let mut ready = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if *ready {
            return Ok(());
        }
        init()?;
        *ready = true;
        Ok(())
    }
}

/// Makes the platform's store the one entries go to, retrying if an earlier
/// attempt failed transiently (for example before the keyring daemon started).
fn store() -> Result<(), String> {
    static STORE: StoreInit = StoreInit::new();
    STORE.ensure(|| {
        #[cfg(all(unix, not(target_os = "macos")))]
        let store = zbus_secret_service_keyring_store::Store::new();
        #[cfg(target_os = "macos")]
        let store = apple_native_keyring_store::keychain::Store::new();
        #[cfg(windows)]
        let store = windows_native_keyring_store::Store::new();
        match store {
            Ok(store) => {
                keyring_core::set_default_store(store);
                Ok(())
            }
            Err(error) => Err(error.to_string()),
        }
    })
}

fn entry(service: &str, account: &str) -> Result<keyring_core::Entry, String> {
    store()?;
    keyring_core::Entry::new(service, account).map_err(|error| error.to_string())
}

/// The password saved for `account`, if there is one.
pub fn get(service: &str, account: &str) -> Result<Option<String>, String> {
    match entry(service, account)?.get_password() {
        Ok(password) => Ok(Some(password)),
        Err(keyring_core::Error::NoEntry) => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

pub fn set(service: &str, account: &str, password: &str) -> Result<(), String> {
    entry(service, account)?
        .set_password(password)
        .map_err(|error| error.to_string())
}

pub fn delete(service: &str, account: &str) -> Result<(), String> {
    match entry(service, account)?.delete_credential() {
        Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_init_retries_after_transient_error() {
        let init = StoreInit::new();
        let mut attempts = 0;

        let err = init
            .ensure(|| {
                attempts += 1;
                Err("keyring daemon unavailable".to_owned())
            })
            .unwrap_err();
        assert_eq!(err, "keyring daemon unavailable");
        assert_eq!(attempts, 1);

        init.ensure(|| {
            attempts += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(attempts, 2);

        // Once initialized, subsequent calls do not re-run init.
        init.ensure(|| {
            attempts += 1;
            Err("must not run again".to_owned())
        })
        .unwrap();
        assert_eq!(attempts, 2);
    }
}
