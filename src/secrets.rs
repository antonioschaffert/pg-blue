//! Connection passwords live in the macOS Keychain, encrypted by the OS and
//! unlocked with the user's login. Saved connections on disk keep only a
//! marker that a secret exists. Other platforms have no secure store wired up
//! yet, so the password stays in the (0600) config file there.

/// Keychain service name for pg-blue entries.
#[cfg(target_os = "macos")]
const SERVICE: &str = "pg-blue";

/// Whether passwords are moved out of the config file on this platform.
pub fn available() -> bool {
    cfg!(target_os = "macos")
}

/// Stores `secret` for `account` (the connection's display name).
#[cfg(target_os = "macos")]
pub fn set(account: &str, secret: &str) -> anyhow::Result<()> {
    security_framework::passwords::set_generic_password(SERVICE, account, secret.as_bytes())?;
    Ok(())
}

/// Reads the secret for `account`, or `None` if there isn't one.
#[cfg(target_os = "macos")]
pub fn get(account: &str) -> Option<String> {
    security_framework::passwords::get_generic_password(SERVICE, account)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
}

/// Removes the secret for `account`; missing entries are fine.
#[cfg(target_os = "macos")]
pub fn delete(account: &str) {
    let _ = security_framework::passwords::delete_generic_password(SERVICE, account);
}

#[cfg(not(target_os = "macos"))]
pub fn set(_: &str, _: &str) -> anyhow::Result<()> {
    anyhow::bail!("no secure store on this platform")
}

#[cfg(not(target_os = "macos"))]
pub fn get(_: &str) -> Option<String> {
    None
}

#[cfg(not(target_os = "macos"))]
pub fn delete(_: &str) {}

/// Splits the password out of a `postgres://user:password@host/db` URL.
/// Returns (url without the password, password).
pub fn split_url_password(url: &str) -> (String, Option<String>) {
    let Some((scheme, rest)) = url.split_once("://") else {
        return (url.to_string(), None);
    };
    // Credentials end at the last '@' before the path, so '@' inside the
    // password (percent-encoded or not) is handled.
    let authority_end = rest.find(['/', '?']).unwrap_or(rest.len());
    let Some(at) = rest[..authority_end].rfind('@') else {
        return (url.to_string(), None);
    };
    let (creds, after) = (&rest[..at], &rest[at..]);
    match creds.split_once(':') {
        Some((user, pw)) if !pw.is_empty() => (format!("{scheme}://{user}{after}"), Some(pw.to_string())),
        _ => (url.to_string(), None),
    }
}

/// Puts `password` back into a URL produced by [`split_url_password`].
pub fn join_url_password(url: &str, password: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let authority_end = rest.find(['/', '?']).unwrap_or(rest.len());
    match rest[..authority_end].rfind('@') {
        Some(at) if !rest[..at].contains(':') => {
            format!("{scheme}://{}:{password}{}", &rest[..at], &rest[at..])
        }
        _ => url.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_password_round_trip() {
        let url = "postgres://app:s3cr%40t@db.example.com:5432/shop?sslmode=require";
        let (clean, pw) = split_url_password(url);
        assert_eq!(clean, "postgres://app@db.example.com:5432/shop?sslmode=require");
        assert_eq!(pw.as_deref(), Some("s3cr%40t"));
        assert_eq!(join_url_password(&clean, pw.as_deref().unwrap()), url);
    }

    #[test]
    fn urls_without_passwords_are_untouched() {
        for url in ["postgres://app@localhost/shop", "postgres://localhost/shop", "not a url"] {
            assert_eq!(split_url_password(url), (url.to_string(), None));
        }
    }
}
