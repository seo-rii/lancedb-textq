//! Admit a request before any handler sees it: identify the key, receive the whole
//! body within limits, then take one of a fixed number of work slots.
use std::{sync::Arc, time::Duration};

use axum::{
    body::Body,
    extract::{MatchedPath, Request, State},
    http::{Method, header},
    middleware::Next,
    response::Response,
};
use bytes::{Bytes, BytesMut};
use futures::StreamExt;
use tokio::sync::Semaphore;

use crate::{
    api::Shared,
    auth::Principal,
    error::{Error, Result},
};

const MAX_SEARCH_BODY: usize = 1 << 20;
const MAX_BODY: usize = 8 << 20;
/// Closing a connection with unread data can reset it before the client sees the
/// response. Read and discard this much of an oversized body first.
const MAX_EXCESS: usize = 16 << 20;

/// Slots for one class of keys. Receiving a body and working on it count
/// separately, so slow clients never hold the slots that searches and writes need.
pub(crate) struct Lane {
    pub name: &'static str,
    uploads: Semaphore,
    upload_timeout: Duration,
    slots: u32,
    work: Arc<Semaphore>,
}

impl Lane {
    fn new(name: &'static str, uploads: usize, upload_timeout: Duration, slots: u32) -> Self {
        Self {
            name,
            uploads: Semaphore::new(uploads),
            upload_timeout,
            slots,
            work: Arc::new(Semaphore::new(slots as usize)),
        }
    }

    pub fn active(&self) -> usize {
        self.slots as usize - self.work.available_permits()
    }
}

/// Search keys often reach browsers, and others can read the optimization key in a task
/// queue. Keep both from starving administrators and writers.
pub(crate) struct Lanes {
    readers: Lane,
    trusted: Lane,
    optimizers: Lane,
}

impl Default for Lanes {
    fn default() -> Self {
        Self {
            readers: Lane::new("reader", 128, Duration::from_secs(10), 16),
            trusted: Lane::new("trusted", 32, Duration::from_secs(60), 16),
            optimizers: Lane::new("optimizer", 32, Duration::from_secs(10), 4),
        }
    }
}

impl Lanes {
    fn of(&self, who: &Principal) -> &Lane {
        match who {
            Principal::Reader { .. } => &self.readers,
            Principal::Admin | Principal::Writer { .. } => &self.trusted,
            Principal::Optimizer => &self.optimizers,
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &Lane> {
        [&self.readers, &self.trusted, &self.optimizers].into_iter()
    }

    /// Wait until every admitted request has finished.
    pub async fn drain(&self) {
        for lane in self.iter() {
            // The semaphores never close.
            let _ = lane.work.acquire_many(lane.slots).await;
        }
    }
}

pub(crate) async fn admit(
    State(app): State<Shared>,
    request: Request,
    next: Next,
) -> Result<Response> {
    let who = app.keys.authenticate(request.headers())?;
    let lane = app.lanes.of(&who);
    let search = request
        .extensions()
        .get::<MatchedPath>()
        .is_some_and(|path| path.as_str().ends_with("search"));
    let limit = if search { MAX_SEARCH_BODY } else { MAX_BODY };
    let cancelable = search || request.method() == Method::GET || request.method() == Method::HEAD;

    let (mut parts, body) = request.into_parts();
    let declared = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
    if declared.is_some_and(|n| n > (limit + MAX_EXCESS) as u64)
        || declared.is_some_and(|n| n > limit as u64) && parts.headers.contains_key(header::EXPECT)
    {
        return Err(Error::too_large(limit));
    }
    let body = {
        let _slot = lane.uploads.try_acquire().map_err(|_| Error::busy())?;
        receive(body, limit, lane.upload_timeout).await?
    };
    let permit = lane
        .work
        .clone()
        .try_acquire_owned()
        .map_err(|_| Error::busy())?;
    parts.extensions.insert(who);
    let request = Request::from_parts(parts, Body::from(body));
    if cancelable {
        let _permit = permit;
        return Ok(next.run(request).await);
    }
    // A client that disconnects drops this future. Finish writes anyway: stopping
    // between a commit and its first index build leaves an index unsearchable.
    tokio::spawn(async move {
        let _permit = permit;
        next.run(request).await
    })
    .await
    .map_err(Error::internal)
}

async fn receive(body: Body, limit: usize, deadline: Duration) -> Result<Bytes> {
    let mut stream = body.into_data_stream();
    let mut received = BytesMut::new();
    let mut size = 0;
    let all = async {
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| Error::bad("request body was interrupted"))?;
            size += chunk.len();
            if size <= limit {
                received.extend_from_slice(&chunk);
            } else if size > limit + MAX_EXCESS {
                break;
            } else {
                received.clear();
            }
        }
        if size > limit {
            return Err(Error::too_large(limit));
        }
        Ok(received.freeze())
    };
    tokio::time::timeout(deadline, all)
        .await
        .map_err(|_| Error::upload_timeout())?
}

#[cfg(test)]
mod tests {
    use std::io;

    use axum::{http::StatusCode, response::IntoResponse};
    use futures::stream;

    use super::*;

    #[tokio::test]
    async fn bodies_are_limited_in_size_and_time() {
        let parts = |parts: &'static [&'static str]| {
            stream::iter(parts).map(|part| Ok::<_, io::Error>(*part))
        };
        let limit = Duration::from_secs(5);
        let body = Body::from_stream(parts(&["abc", "de"]));
        assert_eq!(receive(body, 5, limit).await.unwrap(), "abcde");
        let body = Body::from_stream(parts(&["abc", "def"]));
        let error = receive(body, 5, limit).await.unwrap_err();
        assert_eq!(
            error.into_response().status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        let body = Body::from_stream(parts(&["abc"]).chain(stream::pending()));
        let error = receive(body, 5, Duration::from_millis(5))
            .await
            .unwrap_err();
        assert_eq!(error.into_response().status(), StatusCode::REQUEST_TIMEOUT);
    }
}
