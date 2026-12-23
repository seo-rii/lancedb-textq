//! Read optional settings. An empty value means unset, so a Compose file can pass
//! a variable through without giving it a value.
use std::{env, str::FromStr};

use anyhow::Context;

pub(crate) fn optional(name: &str) -> anyhow::Result<Option<String>> {
    match env::var(name) {
        Ok(value) if !value.is_empty() => Ok(Some(value)),
        Ok(_) | Err(env::VarError::NotPresent) => Ok(None),
        // Never echo the value. It can be a credential.
        Err(env::VarError::NotUnicode(_)) => anyhow::bail!("{name} must be UTF-8"),
    }
}

pub(crate) fn parsed<T>(name: &str) -> anyhow::Result<Option<T>>
where
    T: FromStr,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    optional(name)?
        .map(|value| value.parse())
        .transpose()
        .with_context(|| format!("invalid {name}"))
}
