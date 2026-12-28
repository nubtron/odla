//! Keeps sign-ins from lying around in plain text, where any program that looks
//! through files finds them. They are encrypted, with a key that the system's
//! keychain has. This is not against someone with the time to ask the keychain.
//!
//! Only the key is in there: `security` cuts off what is longer than 4 KB, as
//! tokens can be. It is used rather than the system's own interface, which
//! would ask the user again after each build of odla.

use std::io::Write;
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;

use anyhow::{Context, anyhow, bail, ensure};
use aws_lc_rs::aead::{AES_256_GCM, Aad, NONCE_LEN, Nonce, RandomizedNonceKey};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use futures::future::BoxFuture;
use rig_core::providers::auth::{FileTokenStore, StoreLock, TokenStore};

use crate::settings::{Secrets, Settings};

/// What encrypted text starts with.
const SEALED: &str = "sealed:";
const SERVICE: &str = "odla";
const OLD_SERVICE: &str = "odle";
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
        // Reuse the key so that existing sign-ins still open. Keep the old entry
        // for rollback and for installations that still use it.
        let previous = look_up(OLD_SERVICE)?;
        let new = match previous {
            Some(key) => key,
            None if !create => return Ok(None),
            None => {
                let mut key = Key::default();
                aws_lc_rs::rand::fill(&mut key)?;
                key
            }
        };
        let kept = keep(&STANDARD.encode(new));
        // Another odla may have been first, so what counts is what is there.
        found = look_up(SERVICE)?;
        if found.is_none() {
            kept?;
        }
        ensure!(previous.is_none() || found == previous, "the Odle and Odla keychain entries do not match");
    }
    Ok(found.map(|key| *KEY.get_or_init(|| key)))
}

fn look_up(service: &str) -> anyhow::Result<Option<Key>> {
    let output = if cfg!(target_os = "macos") {
        run("security", &["find-generic-password", "-s", service, "-a", ACCOUNT, "-w"], "")?
    } else {
        run("secret-tool", &["lookup", "service", service, "account", ACCOUNT], "")?
    };
    if output.status.success() {
        let key = STANDARD.decode(output.stdout.trim_ascii()).ok().and_then(|key| key.try_into().ok());
        return Ok(Some(key.with_context(|| format!("the keychain's entry `{service}` is not a key of odla; remove it"))?));
    }
    // 44: there is no such entry. `secret-tool` says nothing then.
    let missing = if cfg!(target_os = "macos") { output.status.code() == Some(44) } else { output.stderr.is_empty() };
    if missing { Ok(None) } else { Err(refused(&output)) }
}

/// The key goes through standard input, as all users can see arguments.
fn keep(key: &str) -> anyhow::Result<()> {
    let output = if cfg!(target_os = "macos") {
        run("security", &["-i"], &format!("add-generic-password -s {SERVICE} -a {ACCOUNT} -w {key}\n"))?
    } else {
        run("secret-tool", &["store", "--label=odla", "service", SERVICE, "account", ACCOUNT], key)?
    };
    ensure!(output.status.success(), refused(&output));
    Ok(())
}

fn refused(output: &Output) -> anyhow::Error {
    let hint = if cfg!(target_os = "macos") { "It may be locked, as over SSH: run `security unlock-keychain`" } else { "It may be locked" };
    anyhow!("the keychain: {}. {hint}, or {OTHERWISE}", String::from_utf8_lossy(&output.stderr).trim())
}

const OTHERWISE: &str = "set `secrets = \"plain\"` in init.lua to keep sign-ins in plain text";

fn run(program: &str, args: &[&str], input: &str) -> anyhow::Result<Output> {
    let child = Command::new(program).args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(error) => bail!("running {program}, to use the keychain: {error}. Install it, or {OTHERWISE}"),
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
