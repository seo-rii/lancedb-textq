//! Admit a request before any handler sees it: identify the key, receive the whole
//! body within limits, then take one of a fixed number of work slots.
use std::{
    convert::Infallible,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use axum::{
    body::{Body, to_bytes},
    extract::{MatchedPath, Request, State},
    http::{Method, header},
    middleware::Next,
    response::Response,
};
use bytes::{Bytes, BytesMut};
use futures::StreamExt;
use http_body::{Frame, SizeHint};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, SemaphorePermit};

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
/// Memory for responses that the clients of one class of keys have not read yet.
const MAX_UNREAD: usize = 128 << 20;
/// Smaller responses always fit, above all those to writes.
const SMALL_RESPONSE: usize = 64 << 10;
/// How long a request waits for a work slot. Short bursts pass, and a client still learns
/// of an overload before it gives up.
const PATIENCE: Duration = Duration::from_millis(500);
/// Pass on this much of a response at a time, to notice when the client has read it.
const CHUNK: usize = 64 << 10;

/// Slots for one class of keys. Receiving a body and working on it count
/// separately, so slow clients never hold the slots that searches and writes need.
pub(crate) struct Lane {
    pub name: &'static str,
    uploads: Semaphore,
    upload_timeout: Duration,
    slots: u32,
    work: Arc<Semaphore>,
    /// Room for unread responses in KiB.
    unread: Arc<Semaphore>,
}

impl Lane {
    fn new(name: &'static str, uploads: usize, upload_timeout: Duration, slots: u32) -> Self {
        Self {
            name,
            uploads: Semaphore::new(uploads),
            upload_timeout,
            slots,
            work: Arc::new(Semaphore::new(slots as usize)),
            unread: Arc::new(Semaphore::new(MAX_UNREAD >> 10)),
        }
    }

    /// Receive a body, then wait a little for a work slot. A waiting request still counts as
    /// an upload, so all bodies together stay within the same limit.
    async fn enter(&self, body: Body, limit: usize) -> Result<(Bytes, OwnedSemaphorePermit)> {
        let _upload = self.uploads.try_acquire().map_err(|_| Error::busy())?;
        let body = receive(body, limit, self.upload_timeout).await?;
        let slot = tokio::time::timeout(PATIENCE, self.work.clone().acquire_owned()).await;
        let slot = slot.map_err(|_| Error::busy())?.map_err(Error::internal)?;
        Ok((body, slot))
    }

    /// Count a large response until its client has read it.
    async fn send(&self, response: Response) -> Result<Response> {
        let (parts, body) = response.into_parts();
        // Handlers return complete bodies, so this copies nothing.
        let rest = to_bytes(body, usize::MAX).await.map_err(Error::internal)?;
        if rest.len() <= SMALL_RESPONSE {
            return Ok(Response::from_parts(parts, Body::from(rest)));
        }
        let size = rest.len().min(MAX_UNREAD) >> 10;
        let room = self.unread.clone().try_acquire_many_owned(size as u32);
        let _room = room.map_err(|_| Error::busy())?;
        Ok(Response::from_parts(
            parts,
            Body::new(Unread { rest, _room }),
        ))
    }

    pub fn active(&self) -> usize {
        self.slots as usize - self.work.available_permits()
    }

    /// Let the parts of an admitted request run at the same time.
    pub fn share(&self) -> Share<'_> {
        let own = Semaphore::new(1);
        Share { lane: self, own }
    }
}

/// The slot of a request, and others that nobody needs right now. Each part takes one, so the
/// work of a lane never takes more memory than its number of slots allows.
pub(crate) struct Share<'a> {
    lane: &'a Lane,
    own: Semaphore,
}

impl Share<'_> {
    pub async fn slot(&self) -> Result<SemaphorePermit<'_>> {
        if let Ok(own) = self.own.try_acquire() {
            return Ok(own);
        }
        // Leave half of the slots to other requests.
        if self.lane.active() < self.lane.slots as usize / 2
            && let Ok(free) = self.lane.work.try_acquire()
        {
            return Ok(free);
        }
        self.own.acquire().await.map_err(Error::internal)
    }
}

struct Unread {
    rest: Bytes,
    _room: OwnedSemaphorePermit,
}

impl http_body::Body for Unread {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<std::result::Result<Frame<Bytes>, Infallible>>> {
        let size = self.rest.len().min(CHUNK);
        let chunk = self.rest.split_to(size);
        Poll::Ready((size > 0).then(|| Ok(Frame::data(chunk))))
    }

    fn is_end_stream(&self) -> bool {
        self.rest.is_empty()
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.rest.len() as u64)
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
    pub fn of(&self, who: &Principal) -> &Lane {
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
    // Only administrators and writers have a use for larger bodies.
    let trusted = matches!(who, Principal::Admin | Principal::Writer { .. });
    let limit = if trusted && !search {
        MAX_BODY
    } else {
        MAX_SEARCH_BODY
    };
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
    let (body, permit) = lane.enter(body, limit).await?;
    parts.extensions.insert(who);
    let request = Request::from_parts(parts, Body::from(body));
    let work = async move {
        let _permit = permit;
        next.run(request).await
    };
    let response = if cancelable {
        work.await
    } else {
        // A client that disconnects drops this future. Finish writes anyway: stopping
        // between a commit and its first index build leaves an index unsearchable.
        tokio::spawn(work).await.map_err(Error::internal)?
    };
    lane.send(response).await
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
                received = BytesMut::new();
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
    async fn unread_responses_are_limited_in_total_size() {
        let lane = Lane::new("reader", 1, Duration::from_secs(1), 1);
        let send = |size: usize| lane.send(vec![b'x'; size].into_response());
        let first = send(MAX_UNREAD / 2).await.unwrap();
        assert_eq!(
            http_body::Body::size_hint(first.body()).exact(),
            Some(MAX_UNREAD as u64 / 2)
        );
        let second = send(MAX_UNREAD / 2).await.unwrap();
        let error = send(SMALL_RESPONSE + 1024).await.unwrap_err();
        assert_eq!(
            error.into_response().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        send(SMALL_RESPONSE).await.unwrap();

        // A client that has read everything or is gone makes room again.
        let body = to_bytes(first.into_body(), usize::MAX).await.unwrap();
        assert_eq!(body, vec![b'x'; MAX_UNREAD / 2]);
        drop(second);
        // One response can be larger than the limit if it is the only one.
        send(MAX_UNREAD + 1).await.unwrap();
    }

    #[tokio::test]
    async fn a_request_waits_a_moment_for_a_free_slot() {
        let lane = Lane::new("reader", 2, Duration::from_secs(1), 1);
        let enter = || lane.enter(Body::from("body"), 10);
        let (_, running) = enter().await.unwrap();
        // The second request gets the slot as soon as the first one has finished.
        let finish = async {
            tokio::time::sleep(PATIENCE / 10).await;
            assert_eq!(lane.active(), 1);
            // It counts as an upload meanwhile, and so there is room for only one more.
            let third = lane.uploads.try_acquire().unwrap();
            assert!(enter().await.is_err());
            drop((third, running));
        };
        let (second, ()) = tokio::join!(enter(), finish);
        let (body, _running) = second.unwrap();
        assert_eq!(body, "body");

        let started = std::time::Instant::now();
        let error = enter().await.unwrap_err();
        assert!(started.elapsed() >= PATIENCE);
        assert_eq!(
            error.into_response().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(lane.uploads.available_permits(), 2);
    }

    #[tokio::test]
    async fn parts_of_a_request_leave_half_of_the_slots_to_others() {
        let lane = Lane::new("reader", 8, Duration::from_secs(1), 6);
        let _admitted = lane.enter(Body::empty(), 10).await.unwrap();
        let share = lane.share();
        let own = share.slot().await.unwrap();
        let free = [share.slot().await.unwrap(), share.slot().await.unwrap()];
        assert_eq!(lane.active(), 3);
        // Further parts wait for the slot of the request, which nobody else can take.
        let mut next = Box::pin(share.slot());
        assert!(futures::poll!(&mut next).is_pending());
        drop(free);
        assert_eq!(lane.active(), 1);
        drop(own);
        let _next = next.await.unwrap();

        // A busy server runs the parts one after the other.
        let _others = lane.work.try_acquire_many(3).unwrap();
        assert!(futures::poll!(Box::pin(share.slot())).is_pending());
    }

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
