//! A lease lets one server at a time work on something that several could start. It
//! only saves work. Lance still arbitrates every commit, so nothing breaks if two
//! servers hold one after a long pause.
use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use lance_io::object_store::ObjectStore;
use object_store::{ObjectStoreExt, PutMode, PutOptions, path::Path};

use crate::error::{Error, Result};

/// A server that stops without a release blocks the others for this long.
const LIFETIME: Duration = Duration::from_secs(300);

pub(crate) struct Lease {
    store: Arc<ObjectStore>,
    path: Path,
}

impl Lease {
    /// Returns nothing if another server holds the lease.
    pub async fn claim(store: Arc<ObjectStore>, path: Path) -> Result<Option<Self>> {
        for _ in 0..2 {
            let create = PutOptions {
                mode: PutMode::Create,
                ..Default::default()
            };
            match store.inner.put_opts(&path, "1".into(), create).await {
                Ok(_) => return Ok(Some(Self { store, path })),
                Err(
                    object_store::Error::AlreadyExists { .. }
                    | object_store::Error::Precondition { .. },
                ) => (),
                Err(e) => return Err(Error::internal(e)),
            }
            match store.inner.head(&path).await {
                Ok(found) => {
                    let renewed = SystemTime::from(found.last_modified);
                    if renewed.elapsed().is_ok_and(|age| age >= LIFETIME) {
                        remove(&store, &path).await?;
                    } else {
                        return Ok(None);
                    }
                }
                // The holder has just released it.
                Err(object_store::Error::NotFound { .. }) => (),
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
                if let Err(error) = self.store.inner.put(&self.path, "1".into()).await {
                    tracing::warn!(%error, "cannot renew a lease");
                }
            }
        };
        let result = tokio::select! {
            result = work => result,
            () = renew => unreachable!("renewal never ends"),
        };
        if let Err(error) = remove(&self.store, &self.path).await {
            tracing::warn!(?error, "cannot release a lease");
        }
        result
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
}
