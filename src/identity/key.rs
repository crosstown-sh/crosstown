//! Private device and admin keys never go to the state directory.
use anyhow::{Result, ensure};
use ring::{
    rand::{SecureRandom, SystemRandom},
    signature::{Ed25519KeyPair, KeyPair},
};
use zeroize::Zeroizing;

use super::{decode, hex};

const SERVICE: &str = "crosstown.identity.v1";

pub fn random() -> Result<[u8; 32]> {
    let mut bytes = [0; 32];
    SystemRandom::new().fill(&mut bytes).map_err(|_| anyhow::anyhow!("system randomness unavailable"))?;
    Ok(bytes)
}

pub fn public(key: &Ed25519KeyPair) -> String {
    hex(key.public_key().as_ref())
}

pub(super) fn pair(seed: &[u8]) -> Result<Ed25519KeyPair> {
    Ed25519KeyPair::from_seed_unchecked(seed).map_err(|_| anyhow::anyhow!("invalid device key"))
}

pub fn ephemeral() -> Result<Ed25519KeyPair> {
    let seed = Zeroizing::new(random()?);
    pair(seed.as_slice())
}

pub fn generate() -> Result<Ed25519KeyPair> {
    let seed = Zeroizing::new(random()?);
    let key = pair(seed.as_slice())?;
    let id = public(&key);
    save(&id, seed.as_slice())?;
    load(&id)
}

pub fn load(id: &str) -> Result<Ed25519KeyPair> {
    decode::<32>(id)?;
    let secret = Zeroizing::new(read(id)?);
    let key = pair(&secret)?;
    ensure!(public(&key) == id, "keychain returned the wrong private key");
    Ok(key)
}

#[cfg(target_os = "macos")]
fn save(id: &str, seed: &[u8]) -> Result<()> {
    security_framework::passwords::set_generic_password(SERVICE, id, seed)?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn read(id: &str) -> Result<Vec<u8>> {
    Ok(security_framework::passwords::get_generic_password(SERVICE, id)?)
}

#[cfg(not(target_os = "macos"))]
fn secret_tool(args: &[&str], id: &str, input: Option<&[u8]>) -> Result<Vec<u8>> {
    use std::{
        process::Command,
        time::{Duration, Instant},
    };
    let output = crate::proc::output(
        Command::new("/usr/bin/secret-tool").args(args).args(["service", SERVICE, "account", id]),
        input,
        Some(Instant::now() + Duration::from_secs(10)),
        true,
    )?;
    ensure!(output.status.success(), "system secret service unavailable or key missing");
    Ok(output.stdout)
}

#[cfg(not(target_os = "macos"))]
fn save(id: &str, seed: &[u8]) -> Result<()> {
    let value = Zeroizing::new(hex(seed));
    secret_tool(&["store", "--label", "crosstown signing key"], id, Some(value.as_bytes()))?;
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn read(id: &str) -> Result<Vec<u8>> {
    let saved = Zeroizing::new(secret_tool(&["lookup"], id, None)?);
    let secret = Zeroizing::new(decode::<32>(std::str::from_utf8(&saved)?.trim())?);
    Ok(secret.to_vec())
}
