//! API keys in the OS keychain (macOS Keychain, Windows Credential Manager,
//! Linux keyutils). Keys are exposed to the providers through environment
//! variables of this process only, named like the config's `api_key_env`.

use glide_core::config::Config;

const SERVICE: &str = "dev.glideact.app";

fn entry(name: &str) -> keyring::Result<keyring::Entry> {
    keyring::Entry::new(SERVICE, name)
}

pub fn get(name: &str) -> Option<String> {
    entry(name)
        .ok()?
        .get_password()
        .ok()
        .filter(|v| !v.is_empty())
}

pub fn set(name: &str, value: &str) -> anyhow::Result<()> {
    entry(name)?.set_password(value)?;
    std::env::set_var(name, value);
    Ok(())
}

pub fn is_set(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| !v.is_empty()) || get(name).is_some()
}

/// Every key name the config refers to.
pub fn key_names(cfg: &Config) -> Vec<String> {
    let mut v: Vec<String> = [
        cfg.planner.api_key_env.clone(),
        Some(cfg.fast.api_key_env.clone()),
        cfg.voice.stt.key_name().map(String::from),
    ]
    .into_iter()
    .flatten()
    .filter(|k| !k.is_empty())
    .collect();
    v.sort();
    v.dedup();
    v
}

/// Copy keychain entries into the environment for keys not already set.
/// Call before starting any thread that reads the environment.
pub fn load_into_env(cfg: &Config) {
    for name in key_names(cfg) {
        if std::env::var(&name).is_err() {
            if let Some(v) = get(&name) {
                std::env::set_var(&name, v);
            }
        }
    }
}
