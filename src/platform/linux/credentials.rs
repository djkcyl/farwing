//! Linux credential storage backed by Secret Service / KWallet (`keyring`).
pub(crate) use keyring::{Entry, Error};

/// Legacy Windows Credential Manager migration does not apply on Linux, where
/// device preferences were never stored as Windows Generic Credentials.
pub(crate) fn enumerate_matching_targets(
    _predicate: impl FnMut(&str) -> bool,
) -> anyhow::Result<Vec<String>> {
    Ok(Vec::new())
}

pub(crate) fn read_target(_target_name: &str) -> Result<Vec<u8>, Error> {
    Err(Error::NoEntry)
}

pub(crate) fn delete_target(_target_name: &str) -> Result<(), Error> {
    Ok(())
}
