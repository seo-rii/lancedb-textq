//! Fill only missing vectors, after schema and batch validation. The source
//! digest lets newer versions reuse an embedding even after a process restart.
use std::{collections::HashMap, sync::Arc};

use arrow_array::{
    BooleanArray, FixedSizeListArray, Float32Array, Int64Array, RecordBatch, StringArray,
};
use futures::TryStreamExt;
use lancedb::{
    Table,
    expr::{col, is_in, lit},
    query::{ExecutableQuery, QueryBase, Select},
};

use crate::{
    error::{Error, Result},
    model::{Attribute, Config},
    profiles::Encoder,
    search::column,
    vector::{EMBEDDING, PRESENT, SOURCE},
};

const BATCH_SIZE: usize = 16;

impl Encoder<'_> {
    pub async fn complete(
        &self,
        table: &Table,
        config: &Config,
        batch: &mut RecordBatch,
    ) -> Result<()> {
        let present = column::<BooleanArray>(batch, PRESENT)?;
        let ids = column::<StringArray>(batch, "doc_key")?;
        let versions = column::<Int64Array>(batch, "revision")?;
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
                let prefix = match attribute {
                    Attribute::Substring { .. } => "text",
                    Attribute::Fulltext { .. } => "body",
                };
                column::<StringArray>(batch, &format!("{prefix}{i}"))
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
        let mut ready = HashMap::new();
        let keys = pending.keys().map(|k| lit((*k).to_owned())).collect();
        let mut prior = table
            .checkout_current()
            .await?
            .query()
            .only_if_expr(is_in(col("doc_key"), keys))
            .select(Select::columns(&["doc_key", "revision", SOURCE, EMBEDDING]))
            .execute()
            .await?;
        while let Some(rows) = prior.try_next().await? {
            let keys = column::<StringArray>(&rows, "doc_key")?;
            let revisions = column::<Int64Array>(&rows, "revision")?;
            let old_sources = column::<StringArray>(&rows, SOURCE)?;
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
                    ready.insert(sources[i].clone(), floats.values().to_vec());
                }
            }
        }
        let mut missing = Vec::new();
        for source in &sources {
            if !source.is_empty()
                && !ready.contains_key(source)
                && let Some(input) = inputs.remove(source)
            {
                missing.push((source, input));
            }
        }
        for chunk in missing.chunks_mut(BATCH_SIZE) {
            let inputs: Vec<_> = chunk
                .iter_mut()
                .map(|(_, input)| std::mem::take(input))
                .collect();
            let vectors = self
                .provider
                .embed(&self.vector.model, &inputs, self.vector.dimensions)
                .await?;
            for ((source, _), vector) in chunk.iter().zip(vectors) {
                ready.insert((*source).clone(), vector);
            }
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
                    ready
                        .get(source)
                        .ok_or_else(|| Error::internal("missing embedding"))?,
                );
            }
            flags.push(present.value(i) || !source.is_empty());
        }
        let schema = batch.schema();
        let mut columns = batch.columns().to_vec();
        let index = |name| schema.index_of(name).map_err(Error::internal);
        columns[index(PRESENT)?] = Arc::new(BooleanArray::from(flags));
        columns[index(SOURCE)?] = Arc::new(StringArray::from(sources));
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
