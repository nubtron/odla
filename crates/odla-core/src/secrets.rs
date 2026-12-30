//! Keeps sign-ins from lying around in plain text, where any program that looks
//! through files finds them. They are encrypted, with a key that the system's
//! keychain has. This is not against someone with the time to ask the keychain.
//!
//! Sign-ins keep only the wrapping key in the keychain: `security` limits the
//! size of what it can store. Provider API keys can be cached there directly.
//! Using `security` lets the user grant access once, rather than at each build.

use std::io::Write;
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;

use anyhow::{Context, anyhow, bail, ensure};
use aws_lc_rs::aead::{AES_256_GCM, Aad, NONCE_LEN, Nonce, RandomizedNonceKey};
use aws_lc_rs::digest::{SHA256, digest};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use futures::future::BoxFuture;
use rig_core::providers::auth::{FileTokenStore, StoreLock, TokenStore};

use crate::settings::{Secrets, Settings};

/// What encrypted text starts with.
const SEALED: &str = "sealed:";
const SERVICE: &str = "odla";
const ACCOUNT: &str = "sign-ins";

type Key = [u8; 32];

/// `text` as it may be saved. `place` is what it is for; it opens only there.
/// May wait for the keychain, as may [`open`].
pub fn seal(text: &str, place: &str) -> anyhow::Result<String> {
    match Settings::load().secrets {
        Secrets::Plain => Ok(text.to_owned()),
        Secrets::Keychain => seal_with(&key(true)?.context("the keychain did not keep the key")?, text, place),
    }
}

/// What [`seal`] was given. `None` if the key is gone, or if it is in plain text
/// and should not be: then the user has to sign in again.
pub fn open(saved: &str, place: &str) -> anyhow::Result<Option<String>> {
    if !is_usable(saved) {
        return Ok(None);
    }
    match saved.strip_prefix(SEALED) {
        Some(sealed) => Ok(key(false)?.and_then(|key| open_with(&key, sealed, place))),
        None => Ok(Some(saved.to_owned())),
    }
}

/// Whether [`open`] would try, without waiting for the keychain.
pub fn is_usable(saved: &str) -> bool {
    saved.starts_with(SEALED) || !saved.is_empty() && Settings::load().secrets == Secrets::Plain
}

fn seal_with(key: &Key, text: &str, place: &str) -> anyhow::Result<String> {
    let mut bytes = text.as_bytes().to_vec();
    let key = RandomizedNonceKey::new(&AES_256_GCM, key)?;
    let nonce = key.seal_in_place_append_tag(Aad::from(place), &mut bytes)?;
    Ok(format!("{SEALED}{}", STANDARD.encode([&nonce.as_ref()[..], &bytes].concat())))
}

fn open_with(key: &Key, sealed: &str, place: &str) -> Option<String> {
    let mut bytes = STANDARD.decode(sealed).ok()?;
    let (nonce, text) = bytes.split_at_mut_checked(NONCE_LEN)?;
    let nonce = Nonce::try_assume_unique_for_key(nonce).ok()?;
    let text = RandomizedNonceKey::new(&AES_256_GCM, key).ok()?.open_in_place(nonce, Aad::from(place), text).ok()?;
    String::from_utf8(text.to_vec()).ok()
}

/// The key in the keychain, which is asked once. `create` makes one if there is none.
fn key(create: bool) -> anyhow::Result<Option<Key>> {
    static KEY: OnceLock<Key> = OnceLock::new();
    if let Some(key) = KEY.get() {
        return Ok(Some(*key));
    }
    let mut found = look_up(SERVICE)?;
    if found.is_none() {
        if !create {
            return Ok(None);
        }
        let mut key = Key::default();
        aws_lc_rs::rand::fill(&mut key)?;
        let kept = keep(&STANDARD.encode(key));
        // Another odla may have been first, so what counts is what is there.
        found = look_up(SERVICE)?;
        if found.is_none() {
            kept?;
        }
    }
    Ok(found.map(|key| *KEY.get_or_init(|| key)))
}

fn look_up(service: &str) -> anyhow::Result<Option<Key>> {
    lookup_password(service, ACCOUNT)?.map(|password| {
        STANDARD.decode(password.trim_ascii()).ok().and_then(|key| key.try_into().ok())
            .with_context(|| format!("the keychain's entry `{service}` is not a key of odla; remove it"))
    }).transpose()
}

fn lookup_password(service: &str, account: &str) -> anyhow::Result<Option<Vec<u8>>> {
    #[cfg(windows)]
    {
        return windows_lookup(service, account);
    }
    #[cfg(not(windows))]
    {
        let output = if cfg!(target_os = "macos") {
            run("security", &["find-generic-password", "-s", service, "-a", account, "-w"], "")?
        } else {
            run("secret-tool", &["lookup", "service", service, "account", account], "")?
        };
        if output.status.success() {
            return Ok(Some(output.stdout));
        }
        // 44: there is no such entry. `secret-tool` says nothing then.
        let missing = if cfg!(target_os = "macos") { output.status.code() == Some(44) } else { output.stderr.is_empty() };
        if missing { Ok(None) } else { Err(refused(&output)) }
    }
}

/// The key goes through standard input, as all users can see arguments.
fn keep(key: &str) -> anyhow::Result<()> {
    let output = store_password(SERVICE, ACCOUNT, key, false)?;
    ensure!(output.status.success(), "{}; {OTHERWISE}", refused(&output));
    Ok(())
}

fn store_password(service: &str, account: &str, password: &str, _replace: bool) -> anyhow::Result<Output> {
    #[cfg(windows)]
    {
        return windows_store(service, account, password);
    }
    #[cfg(not(windows))]
    {
        let replace = _replace;
        if cfg!(target_os = "macos") {
            // All three values are constants or base64, so the interactive command needs no quoting.
            let update = if replace { "-U " } else { "" };
            run("security", &["-i"], &format!("add-generic-password {update}-s {service} -a {account} -w {password}\n"))
        } else {
            run("secret-tool", &["store", &format!("--label={service}"), "service", service, "account", account], password)
        }
    }
}

pub(crate) struct ApiKeyCache(String);

impl ApiKeyCache {
    const SERVICE: &str = "odla-api-keys";

    pub(crate) fn new(provider: &str, command: &str) -> Self {
        // A different command must not get an old key, and a command may itself contain a secret.
        let id = digest(&SHA256, format!("{provider:?}:{command}").as_bytes());
        Self(URL_SAFE_NO_PAD.encode(id))
    }

    pub(crate) fn get(&self, refused: Option<&str>, fetch: impl FnOnce() -> anyhow::Result<String>) -> anyhow::Result<String> {
        let stored = lookup_password(Self::SERVICE, &self.0)?.and_then(|password| {
            String::from_utf8(STANDARD.decode(password.trim_ascii()).ok()?).ok()
        });
        cached_or_fetch(stored, refused, fetch, |key| {
            let password = STANDARD.encode(key);
            let output = store_password(Self::SERVICE, &self.0, &password, true)?;
            // The interactive command may echo the key in its diagnostics.
            ensure!(output.status.success(), "the keychain did not store the API key ({})", output.status);
            Ok(())
        })
    }
}

fn cached_or_fetch(
    cached: Option<String>, refused: Option<&str>, fetch: impl FnOnce() -> anyhow::Result<String>,
    store: impl FnOnce(&str) -> anyhow::Result<()>,
) -> anyhow::Result<String> {
    if let Some(key) = cached.filter(|key| !key.is_empty() && !key.contains(char::is_whitespace) && Some(key.as_str()) != refused) {
        return Ok(key);
    }
    let key = fetch()?;
    if Some(key.as_str()) != refused {
        store(&key)?;
    }
    Ok(key)
}

fn refused(output: &Output) -> anyhow::Error {
    let hint = if cfg!(target_os = "macos") { "It may be locked, as over SSH: run `security unlock-keychain`" } else { "It may be locked" };
    anyhow!("the keychain: {}. {hint}", String::from_utf8_lossy(&output.stderr).trim())
}

const OTHERWISE: &str = "set `secrets = \"plain\"` in init.lua to keep sign-ins in plain text";

fn run(program: &str, args: &[&str], input: &str) -> anyhow::Result<Output> {
    let child = Command::new(program).args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(error) => bail!("running {program}, to use the keychain: {error}"),
    };
    // Why it did not read this is in what it says.
    let _ = child.stdin.take().context("no input")?.write_all(input.as_bytes());
    Ok(child.wait_with_output()?)
}

/// rig's files, sealed.
pub struct SealedStore(pub FileTokenStore);

type Answer<'a, T> = BoxFuture<'a, Result<T, Box<dyn std::error::Error + Send + Sync>>>;

impl TokenStore for SealedStore {
    fn load<'a>(&'a self, key: &'a str) -> Answer<'a, Option<String>> {
        Box::pin(async move {
            let Some(saved) = self.0.load(key).await? else { return Ok(None) };
            let place = key.to_owned();
            Ok(tokio::task::spawn_blocking(move || open(&saved, &place)).await??)
        })
    }

    fn save<'a>(&'a self, key: &'a str, record: &'a str) -> Answer<'a, ()> {
        Box::pin(async move {
            let (record, place) = (record.to_owned(), key.to_owned());
            let sealed = tokio::task::spawn_blocking(move || seal(&record, &place)).await??;
            self.0.save(key, &sealed).await
        })
    }

    fn delete<'a>(&'a self, key: &'a str) -> Answer<'a, ()> {
        self.0.delete(key)
    }

    fn lock<'a>(&'a self, key: &'a str) -> Answer<'a, StoreLock> {
        self.0.lock(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_api_keys_are_shared_until_refused() {
        for (cached, refused, fresh, writes, expected) in [
            (None, None, true, true, "new"),
            (Some("old"), None, false, false, "old"),
            (Some("old"), Some("old"), true, true, "new"),
            (Some("new"), Some("old"), false, false, "new"),
            (Some("old"), Some("new"), false, false, "old"),
            (Some("new"), Some("new"), true, false, "new"),
        ] {
            let mut did_fetch = false;
            let mut did_store = false;
            let key = cached_or_fetch(cached.map(str::to_owned), refused, || {
                did_fetch = true;
                Ok("new".into())
            }, |key| {
                did_store = true;
                assert_eq!(key, "new");
                Ok(())
            }).unwrap();
            assert_eq!((did_fetch, did_store, key.as_str()), (fresh, writes, expected));
        }
        assert_ne!(ApiKeyCache::new("a", "one").0, ApiKeyCache::new("a", "two").0);
        assert_ne!(ApiKeyCache::new("a", "one").0, ApiKeyCache::new("b", "one").0);
    }

    #[test]
    fn only_the_key_and_the_place_open_it() {
        let (key, text) = ([7; 32], "a token ".repeat(2000));
        let sealed = seal_with(&key, &text, "here").unwrap();
        assert!(!sealed.contains("token") && sealed != seal_with(&key, &text, "here").unwrap());
        let sealed = sealed.strip_prefix(SEALED).unwrap();
        assert_eq!(open_with(&key, sealed, "here"), Some(text));
        assert_eq!(open_with(&key, sealed, "there"), None);
        assert_eq!(open_with(&[8; 32], sealed, "here"), None);
        for broken in ["", "AAAA", "not base64!", &sealed[4..]] {
            assert_eq!(open_with(&key, broken, "here"), None);
        }
    }
}
#[cfg(windows)]
fn windows_target(service: &str, account: &str) -> Vec<u16> {
    format!("odla/{service}/{account}").encode_utf16().chain([0]).collect()
}

#[cfg(windows)]
fn windows_lookup(service: &str, account: &str) -> anyhow::Result<Option<Vec<u8>>> {
    use windows_sys::Win32::{
        Foundation::GetLastError,
        Security::Credentials::{CREDENTIALW, CRED_TYPE_GENERIC, CredFree, CredReadW},
    };
    let target = windows_target(service, account);
    let mut found: *mut CREDENTIALW = std::ptr::null_mut();
    // SAFETY: `target` outlives the call and `found` is valid for the result.
    let shown = unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut found) };
    if shown == 0 {
        // SAFETY: reading the last error needs no arguments.
        let error = unsafe { GetLastError() };
        // ERROR_NOT_FOUND: there is no such entry.
        if error == 1168 {
            return Ok(None);
        }
        bail!("the keychain: CredReadW failed with {error}");
    }
    // SAFETY: `found` came from CredReadW, and is freed below.
    let credential = unsafe { &*found };
    let blob = unsafe { std::slice::from_raw_parts(credential.CredentialBlob, credential.CredentialBlobSize as usize) }.to_vec();
    // SAFETY: `found` came from CredReadW and has not been freed.
    unsafe { CredFree(found as *const std::ffi::c_void) };
    Ok(Some(blob))
}

#[cfg(windows)]
fn windows_store(service: &str, account: &str, password: &str) -> anyhow::Result<Output> {
    use std::os::windows::process::ExitStatusExt as _;
    use windows_sys::Win32::{
        Foundation::GetLastError,
        Security::Credentials::{CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CredWriteW},
    };
    let target = windows_target(service, account);
    let user: Vec<u16> = account.encode_utf16().chain([0]).collect();
    let blob = password.as_bytes();
    let mut credential: CREDENTIALW = unsafe { std::mem::zeroed() };
    credential.Type = CRED_TYPE_GENERIC;
    credential.TargetName = target.as_ptr() as *mut u16;
    credential.CredentialBlobSize = blob.len() as u32;
    credential.CredentialBlob = blob.as_ptr() as *mut u8;
    credential.Persist = CRED_PERSIST_LOCAL_MACHINE;
    credential.UserName = user.as_ptr() as *mut u16;
    // SAFETY: the strings and blob outlive the call, and CredWriteW copies them.
    let shown = unsafe { CredWriteW(&credential, 0) };
    if shown == 0 {
        // SAFETY: reading the last error needs no arguments.
        let error = unsafe { GetLastError() };
        bail!("the keychain: CredWriteW failed with {error}");
    }
    Ok(Output { status: std::process::ExitStatus::from_raw(0), stdout: Vec::new(), stderr: Vec::new() })
}
