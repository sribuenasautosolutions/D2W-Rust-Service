//! The requests that wait for a scrape, in memory only: they are lost when the service stops unexpectedly, and the Java
//! backend then fails their runs after its stale-run timeout. A shared queue (Redis, phase 2) would replace this module.

use crate::error::ApiError;
use crate::model::ScrapeRequest;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::mpsc::{self, error::TrySendError};

/// The accepted requests that are not finished: waiting, being scraped or being delivered.
type Unfinished = Arc<Mutex<HashMap<String, ScrapeRequest>>>;

#[derive(Clone)]
pub struct RequestQueue {
    sender: mpsc::Sender<AcceptedRequest>,
    unfinished: Unfinished,
}

pub type QueueReceiver = mpsc::Receiver<AcceptedRequest>;

/// A request taken from the queue. Its number is free again when this is dropped.
#[derive(Debug)]
pub struct AcceptedRequest {
    pub request: ScrapeRequest,
    unfinished: Unfinished,
}

impl Drop for AcceptedRequest {
    fn drop(&mut self) {
        lock(&self.unfinished).remove(&self.request.request_id);
    }
}

impl RequestQueue {
    pub fn new(capacity: usize) -> (Self, QueueReceiver) {
        let (sender, receiver) = mpsc::channel(capacity);
        let queue = Self {
            sender,
            unfinished: Arc::default(),
        };
        (queue, receiver)
    }

    /// Never waits: a full queue refuses the request.
    pub fn push(&self, request: ScrapeRequest, retry_after_seconds: u64) -> Result<(), ApiError> {
        let mut unfinished = lock(&self.unfinished);
        if let Some(other) = unfinished.get(&request.request_id) {
            return Err(if *other == request {
                ApiError::Duplicate
            } else {
                ApiError::RequestIdConflict
            });
        }
        // Reserved first: a refused AcceptedRequest would be dropped here, while the lock is held.
        let place = self.sender.try_reserve().map_err(|error| match error {
            TrySendError::Full(()) => ApiError::QueueFull {
                retry_after_seconds,
            },
            TrySendError::Closed(()) => ApiError::Stopping,
        })?;
        unfinished.insert(request.request_id.clone(), request.clone());
        place.send(AcceptedRequest {
            request,
            unfinished: self.unfinished.clone(),
        });
        Ok(())
    }

    pub fn available(&self) -> usize {
        self.sender.capacity()
    }

    pub fn depth(&self) -> usize {
        self.sender.max_capacity() - self.sender.capacity()
    }
}

fn lock(unfinished: &Unfinished) -> MutexGuard<'_, HashMap<String, ScrapeRequest>> {
    unfinished
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(id: &str, part: &str) -> ScrapeRequest {
        ScrapeRequest {
            request_id: id.into(),
            part_number: part.into(),
            callback_url: "http://localhost/callback".into(),
        }
    }

    #[tokio::test]
    async fn the_queue_is_bounded_and_keeps_a_number_until_its_request_is_finished() {
        let (queue, mut receiver) = RequestQueue::new(2);
        queue.push(request("1", "A"), 9).unwrap();
        assert_eq!(queue.push(request("1", "A"), 9), Err(ApiError::Duplicate));
        assert_eq!(
            queue.push(request("1", "B"), 9),
            Err(ApiError::RequestIdConflict)
        );
        queue.push(request("2", "B"), 9).unwrap();
        assert_eq!(
            queue.push(request("3", "C"), 9),
            Err(ApiError::QueueFull {
                retry_after_seconds: 9
            })
        );
        assert_eq!((queue.depth(), queue.available()), (2, 0));

        let first = receiver.recv().await.unwrap();
        assert_eq!(first.request, request("1", "A"));
        queue.push(request("3", "C"), 9).unwrap();
        assert_eq!(queue.push(request("1", "A"), 9), Err(ApiError::Duplicate));
        drop(first);
        let _second = receiver.recv().await.unwrap();
        queue.push(request("1", "A"), 9).unwrap();

        receiver.close();
        assert_eq!(queue.push(request("4", "D"), 9), Err(ApiError::Stopping));
    }
}
