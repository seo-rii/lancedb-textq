//! Operator-controlled settings live outside immutable table metadata. A caller
//! can select a search mode but can never select an endpoint or export fields.
use std::{collections::HashMap, env, fs::File, io::Read, sync::Arc};

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};

use crate::{
    embedding::Provider,
    error::{Error, Result},
    model::{self, Config},
    natural::Rules,
    query::provided,
    vector::VectorConfig,
};

const MAX_PROFILE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Settings {
    model: String,
    #[serde(default)]
    document_prefix: String,
    #[serde(default)]
    query_prefix: String,
    #[serde(default = "default_input_bytes")]
    max_input_bytes: usize,
}

fn default_input_bytes() -> usize {
    2048
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Profile {
    #[serde(default)]
    pub rules: Rules,
    #[serde(default, deserialize_with = "provided")]
    embedding: Option<Settings>,
    #[serde(skip)]
    provider: Option<Arc<Provider>>,
    #[serde(skip)]
    pub revision: [u8; 32],
    #[serde(skip)]
    provider_revision: [u8; 32],
}

/// Per-index query rules and, if explicitly configured, an HTTP embedding service.
/// The default never sends text outside TextQ.
#[derive(Default)]
pub struct SearchProfiles {
    indexes: HashMap<String, Arc<Profile>>,
    default: Arc<Profile>,
}

impl SearchProfiles {
    /// Load a JSON object keyed by index name. Endpoint and token are operator
    /// settings and are never serialized into an index or returned by the API.
    pub fn from_json(
        json: &str,
        url: Option<&str>,
        key: Option<&str>,
        timeout_ms: u64,
    ) -> anyhow::Result<Self> {
        ensure!(
            json.len() <= MAX_PROFILE_BYTES,
            "search profiles exceed 4 MiB"
        );
        let profiles: HashMap<String, Profile> = serde_json::from_str(json).map_err(|e| {
            anyhow::anyhow!(
                "invalid search profiles at line {}, column {}",
                e.line(),
                e.column()
            )
        })?;
        let needs_provider = profiles.values().any(|p| p.embedding.is_some());
        ensure!(
            needs_provider == url.is_some(),
            "set TEXTQ_EMBEDDING_URL exactly when using embedding profiles"
        );
        ensure!(
            key.is_none() || needs_provider,
            "embedding key requires a provider"
        );
        let provider = url
            .map(|url| Provider::new(url, key, timeout_ms).map(Arc::new))
            .transpose()?;
        let mut result = Self::default();
        for (index, mut profile) in profiles {
            ensure!(
                model::check_index(&index).is_ok(),
                "invalid search profile index name"
            );
            profile
                .rules
                .validate()
                .map_err(|e| anyhow::anyhow!("invalid rules for {index}: {e:?}"))?;
            if let Some(settings) = &profile.embedding {
                ensure!(
                    model::check_id(&settings.model).is_ok(),
                    "invalid embedding model in {index}"
                );
                ensure!(
                    (1..=16_384).contains(&settings.max_input_bytes)
                        && settings.document_prefix.len() <= 256
                        && settings.query_prefix.len() <= 256,
                    "invalid embedding input limit or prefix length in {index}"
                );
                profile.provider = provider.clone();
                // Each input already includes its own prefix and truncation.
                // A query-only change must not invalidate stored document vectors.
                profile.provider_revision =
                    *blake3::hash(&serde_json::to_vec(&(url, &settings.model))?).as_bytes();
            }
            profile.revision = *blake3::hash(&serde_json::to_vec(&(
                &profile.rules,
                &profile.embedding,
                profile.provider_revision,
            ))?)
            .as_bytes();
            result.indexes.insert(index, Arc::new(profile));
        }
        Ok(result)
    }

    /// Read the optional TEXTQ_SEARCH_PROFILES file and embedding environment settings.
    pub fn from_env() -> anyhow::Result<Self> {
        fn optional(name: &str) -> anyhow::Result<Option<String>> {
            match env::var(name) {
                Ok(value) if !value.is_empty() => Ok(Some(value)),
                Ok(_) | Err(env::VarError::NotPresent) => Ok(None),
                Err(_) => anyhow::bail!("invalid {name}"),
            }
        }
        let json = if let Some(path) = optional("TEXTQ_SEARCH_PROFILES")? {
            let mut json = String::new();
            File::open(path)
                .context("cannot open TEXTQ_SEARCH_PROFILES")?
                .take((MAX_PROFILE_BYTES + 1) as u64)
                .read_to_string(&mut json)
                .context("cannot read TEXTQ_SEARCH_PROFILES")?;
            json
        } else {
            "{}".to_owned()
        };
        let timeout = optional("TEXTQ_EMBEDDING_TIMEOUT_MS")?
            .map(|n| n.parse())
            .transpose()
            .context("invalid TEXTQ_EMBEDDING_TIMEOUT_MS")?
            .unwrap_or(2000);
        Self::from_json(
            &json,
            optional("TEXTQ_EMBEDDING_URL")?.as_deref(),
            optional("TEXTQ_EMBEDDING_KEY")?.as_deref(),
            timeout,
        )
    }

    pub(crate) fn get(&self, name: &str) -> Arc<Profile> {
        self.indexes.get(name).unwrap_or(&self.default).clone()
    }
}

pub(crate) struct Encoder<'a> {
    pub provider: &'a Provider,
    pub vector: &'a VectorConfig,
    pub revision: &'a [u8; 32],
    settings: &'a Settings,
}

impl Profile {
    pub fn encoder<'a>(&'a self, config: &'a Config) -> Result<Option<Encoder<'a>>> {
        let Some(settings) = &self.embedding else {
            return Ok(None);
        };
        let vector = config
            .vector
            .as_ref()
            .filter(|v| v.model == settings.model)
            .ok_or_else(|| Error::bad("index vector model must match its embedding profile"))?;
        Ok(Some(Encoder {
            provider: self
                .provider
                .as_deref()
                .ok_or_else(|| Error::unavailable("missing embedding provider"))?,
            vector,
            settings,
            revision: &self.provider_revision,
        }))
    }
}

impl Encoder<'_> {
    pub fn document(&self, fields: impl Iterator<Item = impl AsRef<str>>) -> Option<String> {
        let mut input = self.settings.document_prefix.clone();
        let limit = input.len() + self.settings.max_input_bytes;
        for field in fields {
            let value = field.as_ref();
            if value.is_empty() {
                continue;
            }
            if input.len() > self.settings.document_prefix.len() {
                input.push('\n');
            }
            let count = value.floor_char_boundary((limit - input.len()).min(value.len()));
            input.push_str(&value[..count]);
            if count < value.len() || input.len() >= limit {
                break;
            }
        }
        (input.len() > self.settings.document_prefix.len()).then_some(input)
    }

    pub fn query(&self, q: &str) -> String {
        format!("{}{q}", self.settings.query_prefix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn provider_is_explicit_and_bound_to_the_index_model() {
        let json = r#"{"articles":{"embedding":{"model":"v1","maxInputBytes":6,"documentPrefix":"passage: ","queryPrefix":"query: "}}}"#;
        assert!(SearchProfiles::from_json(json, None, None, 1).is_err());
        let profiles =
            SearchProfiles::from_json(json, Some("http://localhost:8181/embed"), None, 1000)
                .unwrap();
        let mut config: Config = serde_json::from_value(json!({
            "name":"articles","searchableAttributes":[{"type":"substring","field":"title"}],
            "vector":{"model":"v2","dimensions":2,"fields":["title"]}
        }))
        .unwrap();
        let profile = profiles.get("articles");
        assert!(profile.encoder(&config).is_err());
        config.vector.as_mut().unwrap().model = "v1".into();
        assert!(profiles.get("other").encoder(&config).unwrap().is_none());
        let encoder = profile.encoder(&config).unwrap().unwrap();
        assert_eq!(
            encoder.document(["한글을", "more"].into_iter()).as_deref(),
            Some("passage: 한글")
        );
        assert_eq!(encoder.document(["", ""].into_iter()), None);
        assert_eq!(encoder.query("hello"), "query: hello");
    }
}
