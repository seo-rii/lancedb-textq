//! Operator-controlled settings live outside immutable table metadata. A caller
//! can select a search mode but can never select an endpoint or export fields.
use std::{collections::HashMap, fs::File, io::Read, sync::Arc, time::Duration};

use anyhow::{Context, ensure};
use moka::future::Cache;
use serde::{Deserialize, Serialize};

use crate::{
    embedding::{Model, Provider},
    env,
    error::{Error, Result},
    model::{self, Config},
    natural::Rules,
    query::provided,
    vector::VectorConfig,
};

const MAX_PROFILE_BYTES: usize = 4 * 1024 * 1024;
const RECENT_BYTES: u64 = 32 << 20;
const RECENT_TTL: Duration = Duration::from_secs(600);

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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    send_dimensions: bool,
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
    #[serde(skip)]
    recent: Option<Recent>,
}

/// Document vectors that a batch has paid for but may not have committed. If a
/// later request or the write fails, a retry does not send the same text again.
/// Each index has its own store, so a writer cannot probe another index.
pub(crate) type Recent = Cache<String, Arc<[f32]>>;

fn recent() -> Recent {
    Cache::builder()
        .max_capacity(RECENT_BYTES)
        .weigher(|source: &String, vector: &Arc<[f32]>| {
            (source.len() + size_of_val(&vector[..]) + 128) as u32
        })
        .time_to_live(RECENT_TTL)
        .build()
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
                profile.recent = Some(recent());
                // Each input already includes its own prefix and truncation.
                // A query-only change must not invalidate stored document vectors.
                let identity = if settings.send_dimensions {
                    serde_json::to_vec(&(url, &settings.model, "dimensions"))?
                } else {
                    serde_json::to_vec(&(url, &settings.model))?
                };
                profile.provider_revision = *blake3::hash(&identity).as_bytes();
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
        let json = if let Some(path) = env::optional("TEXTQ_SEARCH_PROFILES")? {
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
        let timeout = env::parsed("TEXTQ_EMBEDDING_TIMEOUT_MS")?.unwrap_or(2000);
        Self::from_json(
            &json,
            env::optional("TEXTQ_EMBEDDING_URL")?.as_deref(),
            env::optional("TEXTQ_EMBEDDING_KEY")?.as_deref(),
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
    pub recent: &'a Recent,
    settings: &'a Settings,
}

impl Profile {
    /// Whether the profile fits this index. The caller creating an index can fix a
    /// mismatch. For an existing index only the operator can, see [`Self::encoder`].
    pub fn check(&self, config: &Config) -> Result<()> {
        let Some(settings) = &self.embedding else {
            return Ok(());
        };
        match &config.vector {
            Some(vector) if vector.model == settings.model => Ok(()),
            Some(_) => Err(Error::bad(
                "index vector model must match its embedding profile",
            )),
            None => Err(Error::bad(
                "an index with an embedding profile needs a vector configuration",
            )),
        }
    }

    pub fn encoder<'a>(&'a self, config: &'a Config) -> Result<Option<Encoder<'a>>> {
        let Some(settings) = &self.embedding else {
            return Ok(None);
        };
        let unusable = |reason: &str| {
            tracing::error!(index = %config.name, reason, "embedding profile unusable");
            Error::misconfigured("the server's embedding profile does not match this index")
        };
        self.check(config).map_err(|e| unusable(e.message()))?;
        let (Some(vector), Some(provider), Some(recent)) =
            (&config.vector, self.provider.as_deref(), &self.recent)
        else {
            return Err(unusable("missing embedding provider"));
        };
        Ok(Some(Encoder {
            provider,
            vector,
            settings,
            recent,
            revision: &self.provider_revision,
        }))
    }
}

impl Encoder<'_> {
    pub fn model(&self) -> Model<'_> {
        Model {
            name: &self.vector.model,
            dimensions: self.vector.dimensions,
            send_dimensions: self.settings.send_dimensions,
        }
    }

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
        assert!(profile.check(&config).is_err());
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

    #[test]
    fn requesting_dimensions_changes_the_identity_of_stored_vectors() {
        let revision = |settings: serde_json::Value| {
            let json = json!({"articles":{"embedding":settings}}).to_string();
            SearchProfiles::from_json(&json, Some("http://localhost:8181/embed"), None, 1000)
                .unwrap()
                .get("articles")
                .provider_revision
        };
        let plain = revision(json!({"model":"v1"}));
        // Vectors stored before this option existed must remain reusable.
        let expected = serde_json::to_vec(&(Some("http://localhost:8181/embed"), "v1")).unwrap();
        assert_eq!(plain, *blake3::hash(&expected).as_bytes());
        assert_eq!(
            plain,
            revision(json!({"model":"v1","sendDimensions":false}))
        );
        assert_ne!(plain, revision(json!({"model":"v1","sendDimensions":true})));
    }
}
