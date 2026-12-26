use super::*;

// All entries have the same TTL. Completions are inserted under the cache
// lock, so expiration and both capacity limits can evict from the same end.
// Share request IDs between the lookup table and the insertion queue.
#[derive(Default)]
pub(crate) struct ResponseCache {
    entries: HashMap<Arc<str>, CachedResponse>,
    order: VecDeque<(Instant, Arc<str>)>,
    bytes: usize,
}

impl ResponseCache {
    pub(crate) fn usage(&self) -> (usize, usize) {
        (self.entries.len(), self.bytes)
    }

    pub(crate) fn insert(&mut self, request_id: &str, response: CachedResponse) {
        let key: Arc<str> = request_id.into();
        // Registration only admits a cache miss. Keep the first response
        // and its position even if an ID is accidentally completed twice.
        let std::collections::hash_map::Entry::Vacant(slot) = self.entries.entry(key.clone())
        else {
            return;
        };
        let now = Instant::now();
        self.bytes += response.response_bytes;
        slot.insert(response);
        self.order.push_back((now, key));
        self.prune(now);
    }

    fn prune(&mut self, now: Instant) {
        while let Some((created_at, key)) = self.order.front() {
            if self.entries.len() <= RESPONSE_CACHE_MAX_ENTRIES
                && self.bytes <= RESPONSE_CACHE_MAX_BYTES
                && now.duration_since(*created_at) < CACHE_TTL
            {
                break;
            }
            if let Some(removed) = self.entries.remove(key) {
                self.bytes -= removed.response_bytes;
            }
            self.order.pop_front();
        }
    }

    #[cfg(test)]
    pub(crate) fn expire_oldest(&mut self) {
        self.order.front_mut().unwrap().0 = Instant::now() - CACHE_TTL;
    }
}

pub(crate) enum CachedResponseLookup {
    Hit(ServerEnvelope),
    Conflict,
    Miss,
}

pub(crate) enum InflightRequestRegistration {
    Started(Arc<()>),
    Cached(ServerEnvelope),
    CacheConflict,
    Joined,
    Conflict,
    Full,
}

pub(crate) async fn cached_response(
    state: &AppState,
    request_id: &str,
    method: &str,
    params_hash: &str,
) -> CachedResponseLookup {
    let mut cache = state.response_cache.lock().await;
    cache.prune(Instant::now());
    match cache.entries.get(request_id) {
        Some(entry) if entry.method == method && entry.params_hash == params_hash => {
            CachedResponseLookup::Hit(entry.message.clone())
        }
        Some(_) => CachedResponseLookup::Conflict,
        None => CachedResponseLookup::Miss,
    }
}

// Count the actual JSON bytes, including escaping, without allocating a second
// serialized response. Large histories stop counting at the replay entry cap.
fn response_cache_bytes(message: &ServerEnvelope) -> Option<usize> {
    struct Counter(usize);

    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > RESPONSE_CACHE_MAX_ENTRY_BYTES - self.0 {
                return Err(std::io::ErrorKind::FileTooLarge.into());
            }
            self.0 += bytes.len();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut size = Counter(0);
    serde_json::to_writer(&mut size, message).ok()?;
    Some(size.0)
}

pub(crate) async fn register_inflight_request(
    state: &AppState,
    request_id: &str,
    method: &str,
    params_hash: &str,
    out_tx: &WsOutbound,
) -> InflightRequestRegistration {
    // Registration and completion take these locks in the same order. A
    // response cannot land between a cache miss and joining the live request.
    let mut inflight = state.inflight_requests.lock().await;
    match cached_response(state, request_id, method, params_hash).await {
        CachedResponseLookup::Hit(message) => return InflightRequestRegistration::Cached(message),
        CachedResponseLookup::Conflict => return InflightRequestRegistration::CacheConflict,
        CachedResponseLookup::Miss => {}
    }
    // A slow handler can outlive the TTL. Only expire abandoned registrations,
    // or a second session could drop the reply and let a retry run twice.
    inflight.retain(|_, request| {
        request.owner.strong_count() > 0 || request.created_at.elapsed() < INFLIGHT_REQUEST_TTL
    });

    if let Some(request) = inflight.get_mut(request_id) {
        if request.method != method || request.params_hash != params_hash {
            return InflightRequestRegistration::Conflict;
        }
        if request.waiters.len() >= INFLIGHT_REQUEST_MAX_WAITERS {
            return InflightRequestRegistration::Full;
        }
        request.waiters.push(out_tx.clone());
        return InflightRequestRegistration::Joined;
    }

    if inflight.len() >= INFLIGHT_REQUEST_MAX_ENTRIES {
        return InflightRequestRegistration::Full;
    }

    let owner = Arc::new(());
    inflight.insert(
        request_id.to_string(),
        InflightRequest {
            owner: Arc::downgrade(&owner),
            created_at: Instant::now(),
            method: method.to_string(),
            params_hash: params_hash.to_string(),
            waiters: vec![out_tx.clone()],
        },
    );
    InflightRequestRegistration::Started(owner)
}

pub(crate) async fn resolve_inflight_request(
    state: &AppState,
    request_id: &str,
    owner: Arc<()>,
    message: ServerEnvelope,
    cache_response: bool,
) {
    // Measure and (only on admission) copy the payload outside both locks.
    let cached = if cache_response {
        response_cache_bytes(&message).map(|bytes| (bytes, message.clone()))
    } else {
        None
    };
    let waiters = {
        let mut inflight = state.inflight_requests.lock().await;
        // Only the handler that registered this instance may finish it.
        if inflight
            .get(request_id)
            .is_none_or(|entry| !entry.owner.ptr_eq(&Arc::downgrade(&owner)))
        {
            return;
        }
        let insertion = match cached {
            Some((bytes, copy)) => Some((state.response_cache.lock().await, bytes, copy)),
            None => None,
        };
        let Some(request) = inflight.remove(request_id) else {
            return;
        };
        drop(inflight);
        if let Some((mut cache, response_bytes, message)) = insertion {
            cache.insert(
                request_id,
                CachedResponse {
                    method: request.method,
                    params_hash: request.params_hash,
                    response_bytes,
                    message,
                },
            );
        }
        request.waiters
    };

    let mut waiters = waiters
        .into_iter()
        .filter(|waiter| waiter.invalidation_reason().is_none());
    let Some(last) = waiters.next_back() else {
        return;
    };
    for waiter in waiters {
        let _ = queue_ws_envelope(&waiter, message.clone(), "inflight-response");
    }
    let _ = queue_ws_envelope(&last, message, "inflight-response");
}
