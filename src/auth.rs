//! Keys and what each one can do.
use std::{collections::HashSet, sync::Arc};

use axum::http::{HeaderMap, header};
use serde::Deserialize;
use subtle::ConstantTimeEq;

use crate::{
    error::{Error, Result},
    model,
};

/// Holds the key where a platform needs the `Authorization` header for its own token.
pub(crate) const KEY_HEADER: &str = "x-textq-key";

/// A read-only key. Its immutable scope is assigned by the server operator.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchKey {
    pub key: String,
    pub indexes: Vec<String>,
    pub subject: Option<String>,
}

/// May insert, replace or delete documents only in the listed indexes.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WriteKey {
    pub key: String,
    pub indexes: Vec<String>,
}

#[derive(Clone)]
pub enum Principal {
    Admin,
    Reader {
        indexes: Arc<[String]>,
        subject: Option<String>,
    },
    Writer {
        indexes: Arc<[String]>,
    },
    /// May only optimize, which changes no document. Task queues and schedulers store it.
    Optimizer,
}

impl Principal {
    pub fn admin(&self) -> Result<()> {
        if matches!(self, Self::Admin) {
            Ok(())
        } else {
            Err(Error::forbidden())
        }
    }

    pub fn optimize(&self) -> Result<()> {
        if matches!(self, Self::Admin | Self::Optimizer) {
            Ok(())
        } else {
            Err(Error::forbidden())
        }
    }

    pub fn read(&self, name: &str) -> Result<()> {
        match self {
            Self::Admin => Ok(()),
            Self::Reader { indexes, .. } if indexes.iter().any(|i| i == name) => Ok(()),
            _ => Err(Error::forbidden()),
        }
    }

    pub fn write(&self, name: &str) -> Result<()> {
        match self {
            Self::Admin => Ok(()),
            Self::Writer { indexes } if indexes.iter().any(|i| i == name) => Ok(()),
            _ => Err(Error::forbidden()),
        }
    }
}

pub(crate) struct Keys(Vec<(String, Principal)>);

impl Keys {
    pub fn new(
        master: &str,
        readers: Vec<SearchKey>,
        writers: Vec<WriteKey>,
        optimizer: Option<&str>,
    ) -> anyhow::Result<Self> {
        validate(master)?;
        let mut keys = vec![(master.to_owned(), Principal::Admin)];
        let mut unique = HashSet::from([master.to_owned()]);
        for SearchKey {
            key,
            indexes,
            subject,
        } in readers
        {
            let indexes = scoped(&key, indexes, &mut unique)?;
            if let Some(s) = &subject {
                anyhow::ensure!(model::check_id(s).is_ok(), "invalid key subject");
            }
            keys.push((key, Principal::Reader { indexes, subject }));
        }
        for WriteKey { key, indexes } in writers {
            let indexes = scoped(&key, indexes, &mut unique)?;
            keys.push((key, Principal::Writer { indexes }));
        }
        if let Some(key) = optimizer {
            validate(key)?;
            anyhow::ensure!(unique.insert(key.to_owned()), "duplicate key");
            keys.push((key.to_owned(), Principal::Optimizer));
        }
        Ok(Self(keys))
    }

    pub fn authenticate(&self, headers: &HeaderMap) -> Result<Principal> {
        let key = match headers.get(KEY_HEADER) {
            Some(key) => key.to_str().ok(),
            None => headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok()?.split_once(' '))
                // RFC 9110 makes the scheme name case-insensitive.
                .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
                .map(|(_, key)| key.trim_matches(' ')),
        }
        .ok_or_else(Error::unauthorized)?;
        let mut principal = None;
        for (secret, value) in &self.0 {
            if bool::from(secret.as_bytes().ct_eq(key.as_bytes())) {
                principal = Some(value.clone());
            }
        }
        principal.ok_or_else(Error::unauthorized)
    }
}

fn validate(key: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        (16..=512).contains(&key.len()) && key.bytes().all(|c| c.is_ascii_graphic()),
        "keys must contain 16 to 512 visible ASCII characters"
    );
    Ok(())
}

fn scoped(
    key: &str,
    indexes: Vec<String>,
    unique: &mut HashSet<String>,
) -> anyhow::Result<Arc<[String]>> {
    validate(key)?;
    anyhow::ensure!(unique.insert(key.to_owned()), "duplicate key");
    anyhow::ensure!(
        !indexes.is_empty() && indexes.iter().all(|i| model::check_index(i).is_ok()),
        "each scoped key needs a nonempty list of valid indexes"
    );
    Ok(indexes.into())
}
