//! Loopback-only, request-scoped audit experiments; no current/affinity mutation.
use super::*;

pub(super) const PIN_HEADER: &str = "x-switcher-pin-account";
pub(super) const REQUEST_HEADER: &str = "x-switcher-pin-request-id";

pub(super) fn parse_pin(
    headers: &hyper::HeaderMap,
    peer: std::net::IpAddr,
    method: &Method,
    path: &str,
) -> Result<Option<String>, (StatusCode, String)> {
    if !headers.contains_key(PIN_HEADER) {
        return Ok(None);
    }
    if !peer.is_loopback() {
        return Err((
            StatusCode::FORBIDDEN,
            "Account pinning is only available over a loopback connection".into(),
        ));
    }
    if method != Method::POST || !matches!(path, "/v1/chat/completions" | "/v1/responses") {
        return Err((
            StatusCode::BAD_REQUEST,
            "Account pinning supports POST /v1/chat/completions and POST /v1/responses only".into(),
        ));
    }
    let values: Vec<_> = headers.get_all(PIN_HEADER).iter().collect();
    if values.len() != 1 {
        return Err((
            StatusCode::BAD_REQUEST,
            "Exactly one pin account is required".into(),
        ));
    }
    let id = values[0].to_str().unwrap_or("").trim();
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        return Err((StatusCode::BAD_REQUEST, "Invalid pin account ID".into()));
    }
    Ok(Some(id.into()))
}

fn eligibility(account: &crate::account::Account) -> Result<(), (StatusCode, &'static str)> {
    if !account.is_chatgpt_oauth() {
        return Err((StatusCode::FORBIDDEN, "pin_requires_chatgpt_account"));
    }
    if account.is_banned {
        return Err((StatusCode::FORBIDDEN, "pin_account_banned"));
    }
    if account.is_logged_out || account.is_token_invalid {
        return Err((StatusCode::UNAUTHORIZED, "pin_account_auth_unavailable"));
    }
    if account
        .cached_quota
        .as_ref()
        .is_some_and(|q| !q.has_usable_quota())
    {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            "pin_account_quota_unavailable",
        ));
    }
    if AccountStore::extract_access_token(&account.auth_json).is_none() {
        return Err((StatusCode::UNAUTHORIZED, "pin_account_token_missing"));
    }
    Ok(())
}

pub(super) fn accounts(state: &ProxyState) -> Vec<serde_json::Value> {
    let Ok(store) = state.store.lock() else {
        return vec![];
    };
    let mut accounts:Vec<_>=store.accounts.values().filter(|a|a.is_chatgpt_oauth()).map(|a| {
        let error=eligibility(a).err().map(|(_,code)|code).or_else(||is_in_cooldown(state,&a.id).then_some("pin_account_cooling_down"));
        serde_json::json!({"id":a.id,"name":a.name,"plan":a.cached_quota.as_ref().map(|q|q.plan_type.as_str()),"available":error.is_none() && !is_in_cooldown(state,&a.id),"reason":error})
    }).collect();
    accounts.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    accounts
}

pub(super) fn log(
    request_id: &str,
    account: Option<&str>,
    model: Option<&str>,
    pinned: bool,
    rejected: Option<u16>,
) {
    println!(
        "[TextRequest] {}",
        serde_json::json!({"request_id":request_id,"account_id":if rejected.is_none() {account} else {None},"requested_account_id":if pinned {account} else {None},"model":model.map(|s|s.chars().take(120).collect::<String>()),"pinned":pinned,"rejected_status":rejected})
    );
}

fn reject(
    status: StatusCode,
    code: &str,
    request_id: &str,
    id: &str,
    model: Option<&str>,
) -> Response<ProxyBody> {
    log(request_id, Some(id), model, true, Some(status.as_u16()));
    rejection(status, code, request_id, id, model)
}

fn rejection(
    status: StatusCode,
    code: &str,
    request_id: &str,
    id: &str,
    _model: Option<&str>,
) -> Response<ProxyBody> {
    Response::builder().status(status).header("content-type","application/json").header("x-switcher-request-id",request_id)
        .body(full_body(Bytes::from(serde_json::json!({"error":{"type":if status==StatusCode::TOO_MANY_REQUESTS {"usage_limit_reached"} else {"invalid_request_error"},"code":code,"message":format!("Pinned account {id}: {code}. No account switch or retry was performed."),"account_id":id,"request_id":request_id}}).to_string()))).unwrap()
}

fn chat_failure(raw: &str) -> Option<(StatusCode, &'static str)> {
    match classify_sse_error(raw.as_bytes()) {
        SseErrorClass::PerAccountLimit => {
            return Some((StatusCode::TOO_MANY_REQUESTS, "pin_account_rate_limited"))
        }
        SseErrorClass::GlobalCapacity => {
            return Some((StatusCode::TOO_MANY_REQUESTS, "pin_upstream_capacity"))
        }
        SseErrorClass::None => {}
    }
    if sse_buf_has_banned(raw.as_bytes()) {
        return Some((StatusCode::FORBIDDEN, "pin_account_banned"));
    }
    for line in raw.lines().filter_map(|l| l.strip_prefix("data:")) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
            if matches!(
                v.get("type").and_then(|v| v.as_str()),
                Some("response.failed" | "error")
            ) {
                return Some((StatusCode::BAD_REQUEST, "pin_upstream_rejected"));
            }
        }
    }
    None
}

pub(super) async fn handle(
    state: &ProxyState,
    method: &Method,
    path: &str,
    headers: &hyper::HeaderMap,
    body: &Bytes,
    id: &str,
) -> Response<ProxyBody> {
    let request_id = uuid::Uuid::new_v4().to_string();
    let decoded = match decode_request_body_for_routing(headers, body) {
        Ok(body) => body,
        Err(_) => {
            return reject(
                StatusCode::BAD_REQUEST,
                "pin_invalid_body_encoding",
                &request_id,
                id,
                None,
            )
        }
    };
    let json: serde_json::Value = match serde_json::from_slice(&decoded) {
        Ok(v) => v,
        Err(_) => {
            return reject(
                StatusCode::BAD_REQUEST,
                "pin_invalid_json",
                &request_id,
                id,
                None,
            )
        }
    };
    let selected_model = json.get("model").and_then(|v| v.as_str());
    let valid = state
        .store
        .lock()
        .map_err(|_| (StatusCode::SERVICE_UNAVAILABLE, "pin_store_unavailable"))
        .and_then(|store| {
            store
                .accounts
                .get(id)
                .ok_or((StatusCode::NOT_FOUND, "pin_account_not_found"))
                .and_then(eligibility)
        });
    if let Err((status, code)) = valid {
        return reject(status, code, &request_id, id, selected_model);
    }
    if is_in_cooldown(state, id) {
        return reject(
            StatusCode::TOO_MANY_REQUESTS,
            "pin_account_cooling_down",
            &request_id,
            id,
            selected_model,
        );
    }
    // This per-account fetch never adopts remote current or writes ~/.codex/auth.json.
    let token = match image_proxy::token(state, id, false).await {
        Ok(token) => token,
        Err(_) => {
            return reject(
                StatusCode::UNAUTHORIZED,
                "pin_account_token_unavailable",
                &request_id,
                id,
                selected_model,
            )
        }
    };
    let chat = path.split('?').next() == Some("/v1/chat/completions");
    let want_stream = json
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let mut outgoing = build_upstream_headers(headers, CHATGPT_HOST);
    outgoing.remove("content-encoding");
    outgoing.remove(TURN_STATE_HEADER);
    // Worker SDK callers do not carry Codex transport metadata. Match the
    // existing chat adapter without borrowing its account/affinity routing.
    outgoing.insert(
        reqwest::header::USER_AGENT,
        crate::codex_ua::codex_user_agent().parse().unwrap(),
    );
    outgoing.insert(
        reqwest::header::ACCEPT,
        "text/event-stream".parse().unwrap(),
    );
    outgoing.insert("openai-beta", "responses=experimental".parse().unwrap());
    outgoing.insert(
        "originator",
        crate::codex_ua::CODEX_ORIGINATOR.parse().unwrap(),
    );
    outgoing.insert(
        reqwest::header::CONTENT_TYPE,
        "application/json".parse().unwrap(),
    );
    outgoing.insert(
        reqwest::header::HeaderName::from_static(PIN_HEADER),
        id.parse().unwrap(),
    );
    outgoing.insert(
        reqwest::header::HeaderName::from_static(REQUEST_HEADER),
        request_id.parse().unwrap(),
    );
    let payload = if chat {
        Bytes::from(
            crate::chat_inbound::chat_to_responses_with_vision_model(
                &json,
                "gpt-6-luna",
                &crate::chat_inbound::configured_vision_model(),
            )
            .to_string(),
        )
    } else {
        normalize_chatgpt_responses_body(&decoded, path, headers)
    };
    let response = match forward_with_token(
        state,
        method,
        &format!("{CHATGPT_ORIGIN}/responses"),
        &outgoing,
        &payload,
        &token,
    )
    .await
    {
        Ok(response) => response,
        Err(_) => {
            return rejection(
                StatusCode::BAD_GATEWAY,
                "pin_upstream_transport_unknown",
                &request_id,
                id,
                selected_model,
            )
        }
    };
    let status = response.status();
    if !status.is_success() {
        let mut result = build_stream_response(response, None, None, None);
        result
            .headers_mut()
            .insert("x-switcher-request-id", request_id.parse().unwrap());
        return result;
    }
    if chat {
        let raw = match response.text().await {
            Ok(raw) => raw,
            Err(_) => {
                return rejection(
                    StatusCode::BAD_GATEWAY,
                    "pin_upstream_body_unknown",
                    &request_id,
                    id,
                    selected_model,
                )
            }
        };
        if let Some((status, code)) = chat_failure(&raw) {
            return rejection(status, code, &request_id, id, selected_model);
        }
        if let Some(error) = crate::chat_inbound::extract_upstream_error(&raw) {
            let lower = error.to_lowercase();
            let status = if lower.contains("limit") || lower.contains("429") {
                StatusCode::TOO_MANY_REQUESTS
            } else {
                StatusCode::BAD_REQUEST
            };
            return rejection(
                status,
                "pin_upstream_rejected",
                &request_id,
                id,
                selected_model,
            );
        }
        let model = request_model(&payload).unwrap_or_default();
        if let Some(mut usage) =
            crate::token_tracker::extract_usage_from_sse(raw.as_bytes(), &model)
        {
            usage.account_id = id.into();
            state.tracker.record(usage);
        }
        let parsed = crate::chat_inbound::responses_sse_to_chat(&raw, &model);
        // Pin experiments retain their no-retry contract, but never report empty success.
        if !chat_has_output(&parsed) {
            println!("[ChatInbound] 空响应，pin 不重试 {}", serde_json::json!({
                "request_id":request_id, "account_id":id, "model":model,
                "upstream_status":status.as_u16(), "upstream_body_bytes":raw.len(),
                "upstream_body_preview":upstream_preview(&raw, &token), "pinned":true,
            }));
            return empty_chat_response(&request_id);
        }
        let (content, content_type) = if want_stream {
            (
                crate::chat_inbound::chat_completion_to_sse(&parsed),
                "text/event-stream",
            )
        } else {
            (parsed.to_string(), "application/json")
        };
        return Response::builder()
            .status(200)
            .header("content-type", content_type)
            .header("x-switcher-request-id", request_id)
            .body(full_body(Bytes::from(content)))
            .unwrap();
    }
    // Sniff only the initial Responses error; never trigger generic quota recovery.
    let mut result = if is_sse_response(&response) {
        let h = response.headers().clone();
        let (bytes, ms) = read_bootstrap_caps(state);
        match read_sse_bootstrap(response.bytes_stream().boxed(), bytes, ms).await {
            SseBootstrap::Ready { prefix, rest } => build_stream_response_from_parts(
                status,
                h,
                prefix,
                rest,
                Some(state.tracker.clone()),
                Some(make_pinned_affinity_ctx(state, id)),
                None,
            ),
            SseBootstrap::RateLimitInStream => {
                return rejection(
                    StatusCode::TOO_MANY_REQUESTS,
                    "pin_account_rate_limited",
                    &request_id,
                    id,
                    selected_model,
                )
            }
            SseBootstrap::CapacityInStream => {
                return rejection(
                    StatusCode::TOO_MANY_REQUESTS,
                    "pin_upstream_capacity",
                    &request_id,
                    id,
                    selected_model,
                )
            }
            SseBootstrap::BannedInStream => {
                return rejection(
                    StatusCode::FORBIDDEN,
                    "pin_account_banned",
                    &request_id,
                    id,
                    selected_model,
                )
            }
        }
    } else {
        build_stream_response(
            response,
            Some(state.tracker.clone()),
            Some(make_pinned_affinity_ctx(state, id)),
            None,
        )
    };
    result
        .headers_mut()
        .insert("x-switcher-request-id", request_id.parse().unwrap());
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pin_requires_real_loopback_peer_and_supported_endpoint() {
        let local = "127.0.0.1".parse().unwrap();
        let remote = "192.168.2.29".parse().unwrap();
        let mut h = hyper::HeaderMap::new();
        assert!(parse_pin(&h, remote, &Method::POST, "/v1/responses")
            .unwrap()
            .is_none());
        h.insert(PIN_HEADER, "account-1".parse().unwrap());
        assert_eq!(
            parse_pin(&h, local, &Method::POST, "/v1/responses")
                .unwrap()
                .as_deref(),
            Some("account-1")
        );
        assert_eq!(
            parse_pin(&h, remote, &Method::POST, "/v1/responses")
                .unwrap_err()
                .0,
            403
        );
        assert_eq!(
            parse_pin(&h, local, &Method::POST, "/v1/images/edits")
                .unwrap_err()
                .0,
            400
        );
        h.append(PIN_HEADER, "account-2".parse().unwrap());
        assert!(parse_pin(&h, local, &Method::POST, "/v1/responses").is_err());
    }
    #[test]
    fn pin_headers_never_leave_the_proxy() {
        let mut h = hyper::HeaderMap::new();
        h.insert(PIN_HEADER, "account-1".parse().unwrap());
        h.insert(REQUEST_HEADER, "spoofed".parse().unwrap());
        let out = build_upstream_headers(&h, CHATGPT_HOST);
        assert!(!out.contains_key(PIN_HEADER));
        assert!(!out.contains_key(REQUEST_HEADER));
    }
    #[test]
    fn pin_allows_explicit_image_only_accounts_but_rejects_unusable_accounts() {
        let mut a:crate::account::Account=serde_json::from_value(serde_json::json!({
            "id":"a","name":"Test","created_at":Utc::now(),"auth_json":{"tokens":{"access_token":"eyJ.test","account_id":"workspace"}},
            "text_auto_switch_enabled":false,"image_auto_switch_enabled":true
        })).unwrap();
        let before = serde_json::to_value(&a).unwrap();
        assert!(eligibility(&a).is_ok());
        assert_eq!(serde_json::to_value(&a).unwrap(), before);
        a.is_logged_out = true;
        assert_eq!(eligibility(&a).unwrap_err().0, 401);
        a.is_logged_out = false;
        a.cached_quota=Some(serde_json::from_value(serde_json::json!({"five_hour_left":0,"weekly_left":0,"five_hour_reset":"later","weekly_reset":"later","plan_type":"team","updated_at":Utc::now()})).unwrap());
        assert_eq!(eligibility(&a).unwrap_err().0, 429);
    }
    #[test]
    fn pinned_chat_maps_stream_limit_to_4xx_without_empty_response_retry() {
        let failure="event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"usage_limit_reached\",\"message\":\"usage limit reached\"}}}\n\n";
        assert_eq!(chat_failure(failure).unwrap().0, 429);
        assert!(
            chat_failure("data: {\"type\":\"response.completed\",\"response\":{}}\n\n").is_none()
        );
    }
}
