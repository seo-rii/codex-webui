use super::*;

pub(crate) enum CachedResponseLookup {
    Hit(ServerEnvelope),
    Conflict,
    Miss,
}

pub(crate) enum InflightRequestRegistration {
    Started(Instant),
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
    match cache.get(request_id) {
        Some(entry) if entry.created_at.elapsed() >= CACHE_TTL => {
            cache.remove(request_id);
            CachedResponseLookup::Miss
        }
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

fn prune_response_cache(cache: &mut HashMap<String, CachedResponse>) {
    let now = Instant::now();
    let mut total_bytes = 0;
    cache.retain(|_, entry| {
        if now.duration_since(entry.created_at) >= CACHE_TTL {
            return false;
        }
        total_bytes += entry.response_bytes;
        true
    });
    if cache.len() <= RESPONSE_CACHE_MAX_ENTRIES && total_bytes <= RESPONSE_CACHE_MAX_BYTES {
        return;
    }
    // At steady state evicting a single oldest entry usually suffices.
    if cache.len() <= RESPONSE_CACHE_MAX_ENTRIES + 1
        && let Some((key, oldest)) = cache.iter().min_by_key(|(_, entry)| entry.created_at)
        && total_bytes.saturating_sub(oldest.response_bytes) <= RESPONSE_CACHE_MAX_BYTES
    {
        let key = key.clone();
        cache.remove(&key);
        return;
    }

    let mut entries = cache
        .iter()
        .map(|(key, entry)| (key.clone(), entry.created_at))
        .collect::<Vec<_>>();
    entries.sort_by_key(|(_, created_at)| *created_at);
    for (key, _) in entries.into_iter() {
        if cache.len() <= RESPONSE_CACHE_MAX_ENTRIES && total_bytes <= RESPONSE_CACHE_MAX_BYTES {
            break;
        }
        if let Some(removed) = cache.remove(&key) {
            total_bytes = total_bytes.saturating_sub(removed.response_bytes);
        }
    }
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
    inflight.retain(|_, request| {
        !request.waiters.is_empty() && request.created_at.elapsed() < INFLIGHT_REQUEST_TTL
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

    let created_at = Instant::now();
    inflight.insert(
        request_id.to_string(),
        InflightRequest {
            created_at,
            method: method.to_string(),
            params_hash: params_hash.to_string(),
            waiters: vec![out_tx.clone()],
        },
    );
    InflightRequestRegistration::Started(created_at)
}

pub(crate) async fn resolve_inflight_request(
    state: &AppState,
    request_id: &str,
    started_at: Instant,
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
        // An expired request can finish after this ID has already been reused.
        if inflight
            .get(request_id)
            .is_none_or(|entry| entry.created_at != started_at)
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
                request_id.to_owned(),
                CachedResponse {
                    created_at: Instant::now(),
                    method: request.method,
                    params_hash: request.params_hash,
                    response_bytes,
                    message,
                },
            );
            prune_response_cache(&mut cache);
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
