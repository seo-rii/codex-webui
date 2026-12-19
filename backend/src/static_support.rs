use super::*;
use flate2::{Compression, write::GzEncoder};
use std::io::Write as _;

pub(crate) async fn serve_static_asset(
    state: AppState,
    route_path: &str,
    headers: &HeaderMap,
) -> Response {
    let Some(relative_path) = sanitize_static_relative_path(route_path) else {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    };

    let cache_key = relative_path.to_string_lossy();
    let cacheable = static_asset_backend_cacheable(route_path);
    if cacheable {
        let cached = state
            .static_asset_cache
            .lock()
            .await
            .get(cache_key.as_ref())
            .cloned();
        if let Some(cached) = cached {
            return static_asset_response(cached, headers);
        }
    }

    let asset_path = state.config.static_dir.join(&relative_path);
    if let Some(asset) = load_static_asset(&state.config, &asset_path, route_path).await {
        if cacheable {
            let mut cache = state.static_asset_cache.lock().await;
            if asset.cached_bytes() <= STATIC_ASSET_CACHE_MAX_BYTES {
                cache.insert(cache_key.into_owned(), asset.clone());
            }

            let mut total_bytes = cache
                .values()
                .map(CachedStaticAsset::cached_bytes)
                .sum::<usize>();
            if cache.len() > STATIC_ASSET_CACHE_MAX_ENTRIES
                || total_bytes > STATIC_ASSET_CACHE_MAX_BYTES
            {
                let mut entries = cache
                    .iter()
                    .map(|(key, asset)| (key.clone(), asset.created_at))
                    .collect::<Vec<_>>();
                entries.sort_by_key(|(_, created_at)| *created_at);
                for (key, _) in entries {
                    if cache.len() <= STATIC_ASSET_CACHE_MAX_ENTRIES
                        && total_bytes <= STATIC_ASSET_CACHE_MAX_BYTES
                    {
                        break;
                    }
                    if let Some(removed) = cache.remove(&key) {
                        total_bytes = total_bytes.saturating_sub(removed.cached_bytes());
                    }
                }
            }
        }
        return static_asset_response(asset, headers);
    }

    if looks_like_static_asset(route_path) {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    }

    let fallback_name = if route_path == "/" {
        "index.html"
    } else {
        "200.html"
    };
    let fallback_path = state.config.static_dir.join(fallback_name);
    if let Some(asset) = load_static_asset(&state.config, &fallback_path, route_path).await {
        return static_asset_response(asset, headers);
    }

    (StatusCode::NOT_FOUND, "Not found").into_response()
}

fn sanitize_static_relative_path(route_path: &str) -> Option<PathBuf> {
    let raw = route_path.trim_start_matches('/');
    if raw.is_empty() {
        return Some(PathBuf::from("index.html"));
    }

    let mut sanitized = PathBuf::new();
    for component in Path::new(raw).components() {
        match component {
            Component::Normal(value) => sanitized.push(value),
            Component::CurDir => {}
            Component::ParentDir | Component::Prefix(_) | Component::RootDir => return None,
        }
    }

    if sanitized.as_os_str().is_empty() {
        Some(PathBuf::from("index.html"))
    } else {
        Some(sanitized)
    }
}

fn looks_like_static_asset(route_path: &str) -> bool {
    Path::new(route_path)
        .file_name()
        .and_then(|value| value.to_str())
        .is_some_and(|value| value.contains('.'))
}

fn static_asset_backend_cacheable(route_path: &str) -> bool {
    route_path.starts_with("/_app/immutable/")
}

async fn load_static_asset(
    config: &Config,
    asset_path: &Path,
    route_path: &str,
) -> Option<CachedStaticAsset> {
    let metadata = tokio_fs::metadata(asset_path).await.ok()?;
    if !metadata.is_file() {
        return None;
    }
    if metadata.len() > STATIC_ASSET_MAX_BYTES {
        warn!(
            path = %asset_path.display(),
            size = metadata.len(),
            max_size = STATIC_ASSET_MAX_BYTES,
            "static asset exceeds preview limit"
        );
        return None;
    }

    let content_type = static_content_type(asset_path);
    let cache_control = static_cache_control(route_path, asset_path);

    let bytes = if static_asset_is_text(asset_path) {
        let text = tokio_fs::read_to_string(asset_path).await.ok()?;
        static_text_bytes(text, &config.base_path)
    } else {
        Bytes::from(tokio_fs::read(asset_path).await.ok()?)
    };

    // Build both representations after base-path substitution, independently
    // of which representation the first request happens to accept.
    let gzip = if static_asset_backend_cacheable(route_path)
        && matches!(
            asset_path.extension().and_then(|ext| ext.to_str()),
            Some("js" | "mjs" | "css")
        )
        && bytes.len() >= 1024
    {
        let input = bytes.clone();
        tokio::task::spawn_blocking(move || gzip_if_smaller(&input))
            .await
            .ok()
            .flatten()
    } else {
        None
    };
    Some(CachedStaticAsset {
        created_at: Instant::now(),
        bytes,
        gzip,
        content_type,
        cache_control,
    })
}

fn gzip_if_smaller(bytes: &[u8]) -> Option<Bytes> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(bytes).ok()?;
    let compressed = encoder.finish().ok()?;
    (compressed.len() < bytes.len()).then(|| Bytes::from(compressed.into_boxed_slice()))
}

fn prefers_gzip(headers: &HeaderMap) -> bool {
    let mut gzip = None;
    let mut wildcard = None;
    let mut identity = None;
    for coding in headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
    {
        let (name, weight) = coding
            .split_once(';')
            .map_or((coding, None), |(name, q)| (name, Some(q)));
        let quality = match name.trim() {
            name if name.eq_ignore_ascii_case("gzip") => &mut gzip,
            name if name.eq_ignore_ascii_case("identity") => &mut identity,
            "*" => &mut wildcard,
            _ => continue,
        };
        *quality = Some(weight.map_or(1.0, |weight| {
            weight
                .split_once('=')
                .filter(|(key, _)| key.trim().eq_ignore_ascii_case("q"))
                .and_then(|(_, q)| q.trim().parse::<f32>().ok())
                .filter(|q| (0.0..=1.0).contains(q))
                .unwrap_or(0.0)
        }));
    }
    // Explicit gzip preferences override '*' in either header order.
    let gzip = gzip.or(wildcard).unwrap_or(0.0);
    gzip > 0.0 && gzip >= identity.unwrap_or(0.0)
}

fn static_text_bytes(text: String, base_path: &str) -> Bytes {
    if text.contains(STATIC_BASE_PLACEHOLDER) {
        Bytes::from(text.replace(STATIC_BASE_PLACEHOLDER, base_path))
    } else {
        Bytes::from(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gzip_negotiation_respects_tokens_quality_and_explicit_exclusions() {
        assert!(!prefers_gzip(&HeaderMap::new()));
        for (value, expected) in [
            ("", false),
            ("br, deflate, zstd", false),
            ("notgzip, gzip2", false),
            ("br, GZip", true),
            ("gzip ; Q=0.25", true),
            ("gzip;q=0.000", false),
            ("gzip;q=invalid", false),
            ("gzip;q=0.5, identity;q=0.8", false),
            ("gzip;q=0.5, identity;q=0.2", true),
            ("br, *;q=0.1", true),
            ("*;q=0", false),
            ("gzip;q=0, *", false),
            ("*;q=0, gzip", true),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static(value));
            assert_eq!(prefers_gzip(&headers), expected, "{value}");
        }
        let mut headers = HeaderMap::new();
        headers.append(header::ACCEPT_ENCODING, HeaderValue::from_static("br, *"));
        headers.append(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("gzip;q=0"),
        );
        assert!(!prefers_gzip(&headers));
    }

    #[test]
    fn gzip_discards_larger_encodings() {
        let unique_bytes: Vec<u8> = (0..=255).collect();
        assert!(gzip_if_smaller(&unique_bytes).is_none());
    }

    #[test]
    fn static_text_without_a_placeholder_reuses_the_file_buffer() {
        let input = "export const worker = true;\n".repeat(1_024);
        let allocation = input.as_ptr();
        let len = input.len();
        let result = static_text_bytes(input, "/tools");
        assert_eq!(result.len(), len);
        assert_eq!(result.as_ptr(), allocation);
    }

    #[test]
    fn static_text_rewrites_every_placeholder_for_root_and_nested_mounts() {
        let input = format!("{STATIC_BASE_PLACEHOLDER}/app {STATIC_BASE_PLACEHOLDER}/icon");
        assert_eq!(static_text_bytes(input.clone(), "").as_ref(), b"/app /icon");
        assert_eq!(
            static_text_bytes(input, "/tools/webui").as_ref(),
            b"/tools/webui/app /tools/webui/icon"
        );
    }
}

fn static_asset_response(asset: CachedStaticAsset, request_headers: &HeaderMap) -> Response {
    let gzip = asset
        .gzip
        .as_ref()
        .filter(|_| prefers_gzip(request_headers));
    let mut response = Response::new(Body::from(gzip.unwrap_or(&asset.bytes).clone()));
    let headers = response.headers_mut();
    if asset.gzip.is_some() {
        headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    if gzip.is_some() {
        headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(asset.content_type),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(asset.cache_control),
    );
    if asset.content_type.starts_with("text/html") {
        let mut csp = String::from("default-src 'self'; script-src 'self'");
        if let Ok(html) = std::str::from_utf8(&asset.bytes) {
            let mut offset = 0;
            while let Some(script_start) = html[offset..].find("<script") {
                let script_start = offset + script_start;
                let Some(tag_end) = html[script_start..].find('>') else {
                    break;
                };
                let tag_end = script_start + tag_end;
                let attributes = html[script_start + "<script".len()..tag_end].to_ascii_lowercase();
                let content_start = tag_end + 1;
                let Some(close_start) = html[content_start..].find("</script>") else {
                    break;
                };
                let close_start = content_start + close_start;
                if !attributes.contains("src=") {
                    let script = &html[content_start..close_start];
                    if !script.trim().is_empty() {
                        let digest = <Sha256 as sha2::Digest>::digest(script.as_bytes());
                        let encoded = base64::engine::general_purpose::STANDARD.encode(digest);
                        csp.push_str(" 'sha256-");
                        csp.push_str(&encoded);
                        csp.push('\'');
                    }
                }
                offset = close_start + "</script>".len();
            }
        }
        csp.push_str(" https://hcaptcha.com https://*.hcaptcha.com; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; media-src 'self' blob:; font-src 'self' data:; connect-src 'self' https://hcaptcha.com https://*.hcaptcha.com; worker-src 'self' blob:; frame-src https://hcaptcha.com https://*.hcaptcha.com; object-src 'none'; base-uri 'none'; frame-ancestors 'none'");
        if let Ok(value) = HeaderValue::from_str(&csp) {
            headers.insert(
                header::HeaderName::from_static("content-security-policy"),
                value,
            );
        }
    }
    apply_security_headers(headers);
    response
}

fn static_asset_is_text(asset_path: &Path) -> bool {
    matches!(
        asset_path.extension().and_then(|value| value.to_str()),
        Some("html" | "js" | "mjs" | "css" | "json" | "map" | "svg" | "txt" | "webmanifest")
    )
}

fn static_content_type(asset_path: &Path) -> &'static str {
    match asset_path.extension().and_then(|value| value.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json" | "map" | "webmanifest") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("wasm") => "application/wasm",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn static_cache_control(route_path: &str, asset_path: &Path) -> &'static str {
    if route_path == "/"
        || matches!(
            asset_path.extension().and_then(|value| value.to_str()),
            Some("html")
        )
    {
        "no-store, max-age=0, must-revalidate"
    } else if route_path == "/service-worker.js"
        || route_path == "/_app/version.json"
        || route_path == "/_app/env.js"
    {
        "no-store, max-age=0, must-revalidate"
    } else if matches!(
        asset_path.file_name().and_then(|value| value.to_str()),
        Some("manifest.webmanifest")
    ) {
        "no-cache, max-age=0, must-revalidate"
    } else if route_path.starts_with("/_app/immutable/") {
        "public, max-age=31536000, immutable"
    } else {
        "public, max-age=300, must-revalidate"
    }
}
