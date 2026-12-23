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
                // Local file systems have no conditional updates.
                Err(object_store::Error::NotImplemented { .. }) => {
                    remove(&lease.store, &lease.path).await?;
                }
                Err(e) => return Err(Error::internal(e)),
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
            Err(object_store::Error::NotImplemented { .. }) => {
                self.write(PutMode::Overwrite).await.map(|_| ())
            }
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
            Err(e) => Err(e),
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
    use std::fs::File;

    use super::*;

    #[tokio::test]
    async fn one_holder_at_a_time_until_release_or_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let (store, base) = ObjectStore::from_uri(dir.path().to_str().unwrap())
            .await
            .unwrap();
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
        assert!(claim().await.unwrap().is_some());
        assert!(claim().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_holder_knows_its_own_lease() {
        let dir = tempfile::tempdir().unwrap();
        let local = ObjectStore::from_uri(dir.path().to_str().unwrap()).await;
        let (local, base) = local.unwrap();
        // The first store has no conditional updates.
        for (store, base) in [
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
            if !store.is_local() {
                same.renew().await.unwrap();
            }
            assert_eq!(other.read().await.unwrap().unwrap().2, "b");
            other.release().await.unwrap();
            // A renewal that arrives after the release must not bring the lease back.
            if !store.is_local() {
                other.renew().await.unwrap();
            }
            assert!(claim("c").await.unwrap().is_some());
        }
    }
}
