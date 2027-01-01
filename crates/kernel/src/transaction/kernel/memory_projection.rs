use super::*;

const PREFIX: &[u8] = b"memory-projection-cleanup/";

#[derive(serde::Serialize, serde::Deserialize)]
struct Locator {
    tenant: Option<String>,
    owner: String,
    name: Value,
    deletion_seq: u64,
}

/// Durable filesystem work for a managed memory's canonical deletion.
pub struct MemoryProjectionCleanup {
    pub koid: KOID,
    locator: Locator,
}

impl MemoryProjectionCleanup {
    pub fn tenant(&self) -> Option<&str> {
        self.locator.tenant.as_deref()
    }

    pub fn owner(&self) -> &str {
        &self.locator.owner
    }
}

fn key(id: &KOID) -> Vec<u8> {
    [PREFIX, id.as_bytes()].concat()
}

fn decode(bytes: &[u8]) -> KResult<Locator> {
    serde_json::from_slice(bytes)
        .map_err(|error| KError::Store(format!("memory cleanup locator: {error}")))
}

impl Kernel {
    pub(super) fn stage_memory_projection_cleanup(
        &self,
        batch: &mut WriteBatch,
        head: &KnowledgeObject,
        deletion_seq: u64,
    ) -> KResult<()> {
        if head.metadata.type_name == "Memory"
            && head
                .extensions
                .get(KnowledgeObject::EXT_MANAGED_MEMORY_PROJECTION)
                == Some(&Value::Bool(true))
        {
            if let Some(name @ (Value::Text(_) | Value::Bytes(_))) = head.properties.get("name") {
                let locator = Locator {
                    tenant: head.metadata.tenant.clone(),
                    owner: head.security.owner.clone(),
                    // Keep the stored field envelope when the name is encrypted.
                    name: name.clone(),
                    deletion_seq,
                };
                let bytes = serde_json::to_vec(&locator)
                    .map_err(|error| KError::Store(format!("memory cleanup locator: {error}")))?;
                batch.put(key(&head.koid), bytes);
            }
        }
        Ok(())
    }

    pub fn memory_projection_cleanup_page(
        &self,
        after: Option<KOID>,
        limit: usize,
    ) -> KResult<Vec<MemoryProjectionCleanup>> {
        let after = after.as_ref().map(key);
        self.repo
            .engine()
            .scan_page(PREFIX, after.as_deref(), limit)?
            .into_iter()
            .map(|(key, value)| {
                let id = key[PREFIX.len()..]
                    .try_into()
                    .map_err(|_| KError::Store("invalid memory cleanup key".into()))?;
                Ok(MemoryProjectionCleanup {
                    koid: KOID::from_bytes(id),
                    locator: decode(&value)?,
                })
            })
            .collect()
    }

    pub fn memory_projection_cleanup_name<'a>(
        &self,
        job: &'a MemoryProjectionCleanup,
    ) -> KResult<std::borrow::Cow<'a, str>> {
        match &job.locator.name {
            Value::Text(name) => return Ok(name.as_str().into()),
            Value::Bytes(bytes) => {
                let tenant = job.tenant().unwrap_or("default");
                if let Some(Value::Text(name)) = self
                    .field_crypto
                    .as_ref()
                    .and_then(|crypto| crypto.open_field(&[tenant, "default"], "name", bytes))
                {
                    return Ok(name.into());
                }
            }
            _ => {}
        }
        Err(KError::Store(
            "memory cleanup name could not be decoded".into(),
        ))
    }

    pub fn acknowledge_memory_projection_cleanup(
        &self,
        job: &MemoryProjectionCleanup,
    ) -> KResult<()> {
        let _pipe = self.pipe.lock().unwrap();
        let key = key(&job.koid);
        if let Some(current) = self.repo.engine().get(&key)? {
            if decode(&current)?.deletion_seq == job.locator.deletion_seq {
                let mut batch = WriteBatch::new();
                batch.del(key);
                self.repo.write_batch(&batch)?;
            }
        }
        Ok(())
    }
}
