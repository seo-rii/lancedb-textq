//! Fill only missing vectors, after schema and batch validation. The source
//! digest lets newer versions reuse an embedding even after a process restart.
use std::{
    collections::HashMap,
    future::ready,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use arrow_array::{
    BooleanArray, FixedSizeListArray, Float32Array, Int64Array, RecordBatch, StringArray,
};
use futures::{StreamExt, TryStreamExt, stream};
use lancedb::{
    Table,
    expr::{col, is_in, lit},
    query::{ExecutableQuery, QueryBase, Select},
};

use crate::{
    columns::{self, DOC_KEY, EMBEDDING, EMBEDDING_SOURCE, HAS_EMBEDDING, REVISION},
    document,
    embedding::Refusal,
    error::{Error, Result},
    model::{Attribute, Config},
    profiles::Encoder,
    search::column,
};

const BATCH_SIZE: usize = 16;
const PARALLEL_REQUESTS: usize = 4;

fn rejected() -> Error {
    Error::bad("the embedding provider rejects this text")
}

impl Encoder<'_> {
    pub async fn complete(
        &self,
        table: &Table,
        config: &Config,
        batch: &mut RecordBatch,
    ) -> Result<()> {
        let present = column::<BooleanArray>(batch, HAS_EMBEDDING)?;
        let ids = column::<StringArray>(batch, DOC_KEY)?;
        let versions = column::<Int64Array>(batch, REVISION)?;
        let fields = self
            .vector
            .fields
            .iter()
            .map(|name| {
                let (i, attribute) = config
                    .searchable_attributes
                    .iter()
                    .enumerate()
                    .find(|(_, a)| a.field() == name)
                    .ok_or_else(|| Error::internal("unknown vector field"))?;
                let name = match attribute {
                    Attribute::Substring { .. } => columns::text(i),
                    Attribute::Fulltext { .. } => columns::body(i),
                };
                column::<StringArray>(batch, &name)
            })
            .collect::<Result<Vec<_>>>()?;

        let mut pending = HashMap::new();
        let mut inputs = HashMap::new();
        let mut sources = vec![String::new(); batch.num_rows()];
        for (i, source) in sources.iter_mut().enumerate() {
            if present.value(i) {
                continue;
            }
            let Some(input) = self.document(fields.iter().map(|f| f.value(i))) else {
                continue;
            };
            *source = blake3::keyed_hash(self.revision, input.as_bytes())
                .to_hex()
                .to_string();
            pending.insert(ids.value(i), i);
            inputs.insert(source.clone(), input);
        }
        if pending.is_empty() {
            return Ok(());
        }

        // A scoped writer cannot read an existing payload. Only reuse vectors
        // for the same index, encoder and exact input, never for a changed body.
        let mut embedded = HashMap::<String, Arc<[f32]>>::new();
        let keys = pending.keys().map(|k| lit((*k).to_owned())).collect();
        let mut prior = table
            .checkout_current()
            .await?
            .query()
            .only_if_expr(is_in(col(DOC_KEY), keys))
            .select(Select::columns(&[
                DOC_KEY,
                REVISION,
                EMBEDDING_SOURCE,
                EMBEDDING,
            ]))
            .execute()
            .await?;
        while let Some(rows) = prior.try_next().await? {
            let keys = column::<StringArray>(&rows, DOC_KEY)?;
            let revisions = column::<Int64Array>(&rows, REVISION)?;
            let old_sources = column::<StringArray>(&rows, EMBEDDING_SOURCE)?;
            let old = column::<FixedSizeListArray>(&rows, EMBEDDING)?;
            for j in 0..rows.num_rows() {
                let Some(&i) = pending.get(keys.value(j)) else {
                    continue;
                };
                if versions.value(i) <= revisions.value(j) {
                    // Revisions never move backwards. merge_insert will ignore
                    // this row even if another process commits in the meantime.
                    sources[i].clear();
                } else if sources[i] == old_sources.value(j) {
                    let value = old.value(j);
                    let floats = value
                        .as_any()
                        .downcast_ref::<Float32Array>()
                        .ok_or_else(|| Error::internal("unexpected stored embedding type"))?;
                    embedded.insert(sources[i].clone(), Arc::from(&floats.values()[..]));
                }
            }
        }
        let mut missing = Vec::new();
        for source in &sources {
            if source.is_empty() || embedded.contains_key(source) {
                continue;
            }
            if let Some(vector) = self.recent.get(source).await
                && vector.len() == self.vector.dimensions
            {
                embedded.insert(source.clone(), vector);
            } else if let Some(input) = inputs.remove(source) {
                missing.push((source.clone(), input));
            }
        }
        let chunks: Vec<(Vec<_>, Vec<_>)> = missing
            .chunks(BATCH_SIZE)
            .map(|chunk| chunk.iter().cloned().unzip())
            .collect();
        // After a failure let requests in progress finish, but start no others. The
        // caller sends the batch again and can reuse everything that succeeded.
        let failed = AtomicBool::new(false);
        let mut requests = stream::iter(chunks)
            .take_while(|_| ready(!failed.load(Ordering::Relaxed)))
            .map(|(sources, inputs)| async move {
                let model = self.model();
                match self.provider.embed_with_retries(model, &inputs).await {
                    Ok(vectors) => Ok(sources.into_iter().zip(vectors)),
                    Err(Refusal::Input(i)) => Err((Some(sources[i].clone()), rejected())),
                    Err(Refusal::Other(e)) => Err((None, e)),
                }
            })
            .buffer_unordered(PARALLEL_REQUESTS);
        let mut failure = None;
        while let Some(result) = requests.next().await {
            match result {
                Ok(vectors) => {
                    for (source, vector) in vectors {
                        let vector: Arc<[f32]> = vector.into();
                        self.recent.insert(source.clone(), vector.clone()).await;
                        embedded.insert(source, vector);
                    }
                }
                Err(e) => {
                    failed.store(true, Ordering::Relaxed);
                    failure.get_or_insert(e);
                }
            }
        }
        drop(requests);
        if let Some((source, e)) = failure {
            let position = sources.iter().position(|s| Some(s) == source.as_ref());
            return Err(position.map_or(e.clone(), |i| e.within(document::at(i))));
        }

        let existing = column::<FixedSizeListArray>(batch, EMBEDDING)?;
        let data = existing
            .values()
            .as_any()
            .downcast_ref::<Float32Array>()
            .ok_or_else(|| Error::internal("unexpected embedding array type"))?;
        let mut values = data.values().to_vec();
        let mut flags = Vec::with_capacity(batch.num_rows());
        for (i, (source, vector)) in sources
            .iter()
            .zip(values.chunks_exact_mut(self.vector.dimensions))
            .enumerate()
        {
            if !source.is_empty() {
                vector.copy_from_slice(
                    embedded
                        .get(source)
                        .ok_or_else(|| Error::internal("missing embedding"))?,
                );
            }
            flags.push(present.value(i) || !source.is_empty());
        }
        let schema = batch.schema();
        let mut columns = batch.columns().to_vec();
        let index = |name| schema.index_of(name).map_err(Error::internal);
        columns[index(HAS_EMBEDDING)?] = Arc::new(BooleanArray::from(flags));
        columns[index(EMBEDDING_SOURCE)?] = Arc::new(StringArray::from(sources));
        columns[index(EMBEDDING)?] = Arc::new(FixedSizeListArray::new(
            Arc::new(arrow_schema::Field::new_list_field(
                arrow_schema::DataType::Float32,
                true,
            )),
            self.vector.dimensions as i32,
            Arc::new(Float32Array::from(values)),
            None,
        ));
        *batch = RecordBatch::try_new(schema, columns).map_err(Error::internal)?;
        Ok(())
    }
}
