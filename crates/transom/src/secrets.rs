// SPDX-License-Identifier: GPL-3.0-or-later
//! Password storage in the OS secret store (ADR 0002): libsecret on Linux (the
//! Secret Service, or its portal in Flatpak), Keychain on macOS, Credential Manager on
//! Windows (both through keyring-core's native stores, as in Tributary), and Android's
//! Keystore (`Passwords.java`).

use transom_view::core::secrecy::SecretString;

#[cfg(target_os = "linux")]
mod imp {
    use std::collections::HashMap;

    use transom_view::core::secrecy::zeroize::Zeroize;
    use transom_view::core::secrecy::{ExposeSecret, SecretString};

    fn schema() -> libsecret::Schema {
        let mut attrs = HashMap::new();
        attrs.insert("profile", libsecret::SchemaAttributeType::String);
        libsecret::Schema::new(
            "io.github.jm2.Transom.Password",
            libsecret::SchemaFlags::NONE,
            attrs,
        )
    }

    fn attrs(profile_id: &str) -> HashMap<&str, &str> {
        HashMap::from([("profile", profile_id)])
    }

    /// The password libsecret found, as bytes (`secret`), zeroed here once copied into
    /// the [`SecretString`]: one copy, of exactly its size, so nothing is left behind
    /// in memory that isn't zeroed. `None` if it isn't UTF-8 (a password Transom
    /// stored always is).
    fn password_from(secret: &mut Vec<u8>) -> Option<SecretString> {
        let password = std::str::from_utf8(secret).ok().map(SecretString::from);
        secret.zeroize();
        password
    }

    // The binary lookup and store: libsecret keeps the password in its own memory,
    // which it locks into RAM and zeroes when freed (unless it can't lock any: then
    // it uses ordinary memory, and doesn't), and hands it over as bytes. The plain
    // ones copy it into a string that is freed without zeroing (and the store into
    // two more on the way in).
    pub async fn lookup(profile_id: &str) -> Option<SecretString> {
        match libsecret::password_lookup_binary_future(Some(&schema()), attrs(profile_id)).await {
            Ok(v) => v.and_then(|v| {
                let password = password_from(&mut v.get());
                if password.is_none() {
                    tracing::warn!("the stored password isn't text; ignoring it");
                }
                password
            }),
            Err(e) => {
                tracing::warn!("secret lookup failed: {e}");
                None
            }
        }
    }

    pub async fn store(
        profile_id: &str,
        label: &str,
        password: &SecretString,
    ) -> Result<(), String> {
        // What `password_store_future` stores, without its own copy of the password.
        // Making the value still copies it once on the way to C, unzeroed.
        let value = libsecret::Value::new(password.expose_secret(), "text/plain");
        libsecret::password_store_binary_future(
            Some(&schema()),
            attrs(profile_id),
            Some(libsecret::COLLECTION_DEFAULT),
            label,
            &value,
        )
        .await
        .map_err(|e| e.to_string())
    }

    pub async fn clear(profile_id: &str) -> Result<(), String> {
        libsecret::password_clear_future(Some(&schema()), attrs(profile_id))
            .await
            .map(|_removed| ())
            .map_err(|e| e.to_string())
    }

    pub const AVAILABLE: bool = true;

    #[cfg(test)]
    mod tests {
        use super::password_from;
        use transom_view::core::secrecy::ExposeSecret;

        #[test]
        fn the_password_is_taken_and_its_bytes_zeroed() {
            let mut secret = "pässwörd".as_bytes().to_vec();
            let p = password_from(&mut secret).expect("UTF-8");
            assert_eq!(p.expose_secret(), "pässwörd");
            assert!(secret.is_empty(), "zeroize clears what it zeroed");

            let mut binary = vec![b'p', 0xff, b'w'];
            assert!(password_from(&mut binary).is_none());
            assert!(binary.is_empty());
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
mod imp {
    use std::sync::Arc;

    use transom_view::core::secrecy::{ExposeSecret, SecretString};

    const SERVICE: &str = "io.github.jm2.Transom";

    fn native_store() -> Result<Arc<keyring_core::CredentialStore>, String> {
        // Built per operation, so a store that failed to open can be retried.
        #[cfg(target_os = "macos")]
        let s: Arc<keyring_core::CredentialStore> =
            apple_native_keyring_store::keychain::Store::new().map_err(|e| e.to_string())?;
        #[cfg(target_os = "windows")]
        let s: Arc<keyring_core::CredentialStore> =
            windows_native_keyring_store::Store::new().map_err(|e| e.to_string())?;
        Ok(s)
    }

    fn entry(profile_id: &str) -> Result<keyring_core::Entry, String> {
        native_store()?
            .build(SERVICE, profile_id, None)
            .map_err(|e| e.to_string())
    }

    /// Keychain/Credential Manager calls block (and may show a system prompt):
    /// run them off the GTK main thread.
    async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
        gtk::gio::spawn_blocking(f).await.ok()
    }

    pub async fn lookup(profile_id: &str) -> Option<SecretString> {
        let id = profile_id.to_string();
        let r = blocking(move || entry(&id)?.get_password().map_err(|e| e.to_string())).await?;
        match r {
            Ok(p) => Some(SecretString::from(p)),
            Err(e) => {
                tracing::debug!("no stored password: {e}");
                None
            }
        }
    }

    pub async fn store(
        profile_id: &str,
        _label: &str,
        password: &SecretString,
    ) -> Result<(), String> {
        let id = profile_id.to_string();
        let pw = SecretString::from(password.expose_secret().to_string());
        blocking(move || {
            entry(&id)?
                .set_password(pw.expose_secret())
                .map_err(|e| e.to_string())
        })
        .await
        .unwrap_or_else(|| Err("password storage task failed".into()))
    }

    pub async fn clear(profile_id: &str) -> Result<(), String> {
        let id = profile_id.to_string();
        blocking(move || match entry(&id)?.delete_credential() {
            Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
            Err(e) => Err(e.to_string()),
        })
        .await
        .unwrap_or_else(|| Err("password removal task failed".into()))
    }

    pub const AVAILABLE: bool = true;
}

#[cfg(target_os = "android")]
mod imp {
    use transom_view::core::secrecy::{ExposeSecret, SecretString};

    /// The Keystore is another process, and its first key takes a moment to make.
    async fn blocking<T: Send + 'static>(
        f: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        gtk::gio::spawn_blocking(f)
            .await
            .unwrap_or_else(|_| Err("password storage task failed".into()))
    }

    pub async fn lookup(profile_id: &str) -> Option<SecretString> {
        let id = profile_id.to_string();
        match blocking(move || transom_android::lookup_password(&id)).await {
            Ok(p) => p.map(SecretString::from),
            Err(e) => {
                tracing::warn!("secret lookup failed: {e}");
                None
            }
        }
    }

    pub async fn store(
        profile_id: &str,
        _label: &str,
        password: &SecretString,
    ) -> Result<(), String> {
        let (id, pw) = (profile_id.to_string(), password.clone());
        blocking(move || transom_android::store_password(&id, Some(pw.expose_secret()))).await
    }

    pub async fn clear(profile_id: &str) -> Result<(), String> {
        let id = profile_id.to_string();
        blocking(move || transom_android::store_password(&id, None)).await
    }

    pub const AVAILABLE: bool = true;
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "android"
)))]
mod imp {
    use transom_view::core::secrecy::SecretString;

    pub async fn lookup(_profile_id: &str) -> Option<SecretString> {
        None
    }

    pub async fn store(_: &str, _: &str, _: &SecretString) -> Result<(), String> {
        Err("saving passwords isn't supported on this platform".into())
    }

    pub async fn clear(_profile_id: &str) -> Result<(), String> {
        Ok(()) // nothing can have been saved
    }

    pub const AVAILABLE: bool = false;
}

/// Whether passwords can be remembered on this platform.
pub const AVAILABLE: bool = imp::AVAILABLE;

pub async fn lookup(profile_id: &str) -> Option<SecretString> {
    imp::lookup(profile_id).await
}

pub async fn store(profile_id: &str, label: &str, password: &SecretString) -> Result<(), String> {
    imp::store(profile_id, label, password).await
}

/// Forget the profile's saved password. Ok when there was none.
pub async fn clear(profile_id: &str) -> Result<(), String> {
    imp::clear(profile_id).await
}

/// [`clear`] for when nobody is waiting on the result: a failure is logged.
pub async fn clear_logged(profile_id: &str) {
    if let Err(e) = clear(profile_id).await {
        tracing::warn!("forgetting the saved password: {e}");
    }
}
