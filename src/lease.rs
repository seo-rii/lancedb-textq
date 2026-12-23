//! A lease lets one server at a time work on something that several could start. It
//! only saves work. Two servers can still hold one after a long pause, and then
//! [`SameTable`](crate::commit::SameTable) and Lance arbitrate between their commits.
use std::{
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, SystemTime},
};

use lance_io::object_store::ObjectStore;
use object_store::{ObjectStoreExt, PutMode, PutOptions, UpdateVersion, path::Path};
use uuid::Uuid;

use crate::error::{Error, Result};

/// A server that stops without a release blocks the others for this long.
const LIFETIME: Duration = Duration::from_secs(300);

pub(crate) struct Lease {
    store: Arc<ObjectStore>,
    path: Path,
    /// The content tells whose lease it is.
    owner: String,
    /// The object that this holder wrote last.
    written: Mutex<UpdateVersion>,
}

impl Lease {
    /// Returns nothing if another server holds the lease.
    pub async fn claim(store: Arc<ObjectStore>, path: Path) -> Result<Option<Self>> {
        Self::claim_as(Uuid::new_v4().to_string(), store, path).await
    }

    async fn claim_as(owner: String, store: Arc<ObjectStore>, path: Path) -> Result<Option<Self>> {
        let lease = Self {
            store,
            path,
            owner,
            written: Mutex::new(UpdateVersion {
                e_tag: None,
                version: None,
            }),
        };
        for _ in 0..2 {
            if lease
                .write(PutMode::Create)
                .await
                .map_err(Error::internal)?
            {
                return Ok(Some(lease));
            }
            let Some((found, renewed, owner)) = lease.read().await? else {
                // The holder has just released it.
                continue;
            };
            if owner == lease.owner {
                // The answer to our first attempt was lost and the client tried again.
                lease.remember(found);
                return Ok(Some(lease));
            }
            if !renewed.elapsed().is_ok_and(|age| age >= LIFETIME) {
                return Ok(None);
            }
            // Only one of the servers that see an expired lease can replace it.
            match lease.write(PutMode::Update(found)).await {
                Ok(true) => return Ok(Some(lease)),
                Ok(false) => return Ok(None),
                // Local file systems have no conditional updates. Other stores need not
                // support them either, and reject them with an error of their own.
                Err(_) => remove(&lease.store, &lease.path).await?,
            }
        }
        Ok(None)
    }

    /// Keep the lease until the work ends, then release it.
    pub async fn hold<T>(self, work: impl Future<Output = T>) -> T {
        let renew = async {
            loop {
                tokio::time::sleep(LIFETIME / 5).await;
                if let Err(error) = self.renew().await {
                    tracing::warn!(%error, "cannot renew a lease");
                }
            }
        };
        let result = tokio::select! {
            result = work => result,
            () = renew => unreachable!("renewal never ends"),
        };
        if let Err(error) = self.release().await {
            tracing::warn!(error = error.detail(), "cannot release a lease");
        }
        result
    }

    /// A renewal can still be on its way when the work ends. The condition keeps it from
    /// creating the lease again after the release, and from taking it from a new holder.
    async fn renew(&self) -> object_store::Result<()> {
        match self.write(PutMode::Update(self.last())).await {
            Ok(true) => Ok(()),
            Ok(false) => {
                // The answer to an earlier renewal may have been lost.
                if let Ok(Some((found, _, owner))) = self.read().await
                    && owner == self.owner
                {
                    self.remember(found);
                }
                Ok(())
            }
            // See above. Without the condition, look first whose lease it is.
            Err(e) => match self.read().await {
                Ok(Some((_, _, owner))) if owner == self.owner => {
                    self.write(PutMode::Overwrite).await.map(|_| ())
                }
                Ok(_) => Ok(()),
                Err(_) => Err(e),
            },
        }
    }

    async fn release(&self) -> Result<()> {
        // After a long pause, the lease can belong to another server.
        match self.read().await? {
            Some((_, _, owner)) if owner == self.owner => remove(&self.store, &self.path).await,
            _ => Ok(()),
        }
    }

    /// Returns false if the condition of this mode does not hold.
    async fn write(&self, mode: PutMode) -> object_store::Result<bool> {
        let options = PutOptions {
            mode,
            ..Default::default()
        };
        let owner = self.owner.clone().into();
        match self.store.inner.put_opts(&self.path, owner, options).await {
            Ok(object) => {
                self.remember(object.into());
                Ok(true)
            }
            Err(
                object_store::Error::AlreadyExists { .. }
                | object_store::Error::Precondition { .. }
                | object_store::Error::NotFound { .. },
            ) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The stored object and whose lease it is.
    async fn read(&self) -> Result<Option<(UpdateVersion, SystemTime, String)>> {
        let found = match self.store.inner.get(&self.path).await {
            Ok(found) => found,
            Err(object_store::Error::NotFound { .. }) => return Ok(None),
            Err(e) => return Err(Error::internal(e)),
        };
        let meta = found.meta.clone();
        let owner = found.bytes().await.map_err(Error::internal)?;
        let object = UpdateVersion {
            e_tag: meta.e_tag,
            version: meta.version,
        };
        let owner = String::from_utf8_lossy(&owner).into_owned();
        Ok(Some((object, meta.last_modified.into(), owner)))
    }

    fn last(&self) -> UpdateVersion {
        let written = self.written.lock().unwrap_or_else(PoisonError::into_inner);
        written.clone()
    }

    fn remember(&self, object: UpdateVersion) {
        *self.written.lock().unwrap_or_else(PoisonError::into_inner) = object;
    }
}

async fn remove(store: &ObjectStore, path: &Path) -> Result<()> {
    match store.inner.delete(path).await {
        Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
        Err(e) => Err(Error::internal(e)),
    }
}

#[cfg(test)]
mod tests {
    use std::{fmt, fs::File};

    use futures::stream::BoxStream;
    use object_store::{
        CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta,
        ObjectStore as Store, PutMultipartOptions, PutPayload, PutResult,
    };

    use super::*;

    /// Creates objects conditionally but does not know any other condition.
    #[derive(Debug)]
    struct CreateOnly(Arc<dyn Store>);

    impl fmt::Display for CreateOnly {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            self.0.fmt(f)
        }
    }

    #[async_trait::async_trait]
    impl Store for CreateOnly {
        async fn put_opts(
            &self,
            path: &Path,
            data: PutPayload,
            options: PutOptions,
        ) -> object_store::Result<PutResult> {
            if matches!(options.mode, PutMode::Update(_)) {
                return Err(object_store::Error::Generic {
                    store: "test",
                    source: "HTTP 501".into(),
                });
            }
            self.0.put_opts(path, data, options).await
        }

        async fn put_multipart_opts(
            &self,
            path: &Path,
            options: PutMultipartOptions,
        ) -> object_store::Result<Box<dyn MultipartUpload>> {
            self.0.put_multipart_opts(path, options).await
        }

        async fn get_opts(
            &self,
            path: &Path,
            options: GetOptions,
        ) -> object_store::Result<GetResult> {
            self.0.get_opts(path, options).await
        }

        fn delete_stream(
            &self,
            paths: BoxStream<'static, object_store::Result<Path>>,
        ) -> BoxStream<'static, object_store::Result<Path>> {
            self.0.delete_stream(paths)
        }

        fn list(
            &self,
            prefix: Option<&Path>,
        ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
            self.0.list(prefix)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&Path>,
        ) -> object_store::Result<ListResult> {
            self.0.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &Path,
            to: &Path,
            options: CopyOptions,
        ) -> object_store::Result<()> {
            self.0.copy_opts(from, to, options).await
        }
    }

    fn create_only(store: &ObjectStore) -> Arc<ObjectStore> {
        let mut store = store.clone();
        store.inner = Arc::new(CreateOnly(store.inner));
        Arc::new(store)
    }

    #[tokio::test]
    async fn one_holder_at_a_time_until_release_or_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let (local, base) = ObjectStore::from_uri(dir.path().to_str().unwrap())
            .await
            .unwrap();
        for store in [create_only(&local), local] {
            expire(&dir, store, &base).await;
        }
    }

    async fn expire(dir: &tempfile::TempDir, store: Arc<ObjectStore>, base: &Path) {
        let claim = || Lease::claim(store.clone(), base.clone().join("lease"));
        let first = claim().await.unwrap().unwrap();
        assert!(claim().await.unwrap().is_none());
        let busy = first.hold(async { claim().await.unwrap().is_none() }).await;
        assert!(busy);

        // This holder stops without a release.
        assert!(claim().await.unwrap().is_some());
        let file = File::options()
            .write(true)
            .open(dir.path().join("lease"))
            .unwrap();
        file.set_modified(SystemTime::now() - LIFETIME / 2).unwrap();
        assert!(claim().await.unwrap().is_none());
        file.set_modified(SystemTime::now() - LIFETIME).unwrap();
        let last = claim().await.unwrap().unwrap();
        assert!(claim().await.unwrap().is_none());
        last.release().await.unwrap();
    }

    #[tokio::test]
    async fn a_holder_knows_its_own_lease() {
        let dir = tempfile::tempdir().unwrap();
        let local = ObjectStore::from_uri(dir.path().to_str().unwrap()).await;
        let (local, base) = local.unwrap();
        // Only the last store has conditional updates.
        for (store, base) in [
            (create_only(&local), base.clone()),
            (local, base),
            (Arc::new(ObjectStore::memory()), Path::default()),
        ] {
            let path = base.join("lease");
            let claim = |owner: &str| Lease::claim_as(owner.into(), store.clone(), path.clone());
            let first = claim("a").await.unwrap().unwrap();
            // The client repeats a request if its answer gets lost.
            let same = claim("a").await.unwrap().unwrap();
            assert!(claim("b").await.unwrap().is_none());
            for _ in 0..3 {
                same.renew().await.unwrap();
                first.renew().await.unwrap();
            }
            assert_eq!(first.read().await.unwrap().unwrap().2, "a");

            // Nobody releases or renews the lease of another holder.
            first.release().await.unwrap();
            let other = claim("b").await.unwrap().unwrap();
            same.release().await.unwrap();
            same.renew().await.unwrap();
            assert_eq!(other.read().await.unwrap().unwrap().2, "b");
            other.release().await.unwrap();
            // A renewal that arrives after the release must not bring the lease back.
            other.renew().await.unwrap();
            let last = claim("c").await.unwrap().unwrap();
            last.release().await.unwrap();
        }
    }
}
