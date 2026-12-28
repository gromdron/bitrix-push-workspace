use axum::{
    body::{Body, Bytes},
    extract::{Query, State},
    http::HeaderMap,
    response::Response,
};
use log::{debug, info};
use std::sync::Arc;

use crate::channel::{ChannelParseOptions, parse_channel_ids};
use crate::commands::{RequestContext, process_client_request};
use crate::handlers::rest_handler::{command_http_response, handle_protocol_http_success};
use crate::models::{BitrixPubQuery, MessageSender, Receiver};
use crate::state::AppState;

pub async fn push_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<BitrixPubQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    debug!("Params {:?}", query);
    debug!(
        "Body length: {} bytes, binaryMode={:?}",
        body.len(),
        query.binary_mode
    );

    if query.binary_mode.as_deref() == Some("true") {
        let result = process_client_request(&state, &body, RequestContext::trusted()).await;
        return command_http_response(result);
    }

    publish_plain(state, query, headers, body).await;
    handle_protocol_http_success("text/plain", Body::empty())
}

async fn publish_plain(
    state: Arc<AppState>,
    query: BitrixPubQuery,
    headers: HeaderMap,
    body: Bytes,
) {
    if body.is_empty() {
        return;
    }

    let Some(channels) = query.channel_id else {
        return;
    };
    let Ok(subscriptions) = parse_channel_ids(
        &channels,
        ChannelParseOptions {
            verify_private: false,
            check_signatures: state.check_signatures,
        },
        &state.signature,
    ) else {
        return;
    };

    let receivers: Vec<Receiver> = subscriptions
        .into_iter()
        .flat_map(|subscription| {
            let private = Receiver {
                id: subscription.private,
                is_private: true,
                signature: vec![],
            };
            let public = subscription.public.map(|id| Receiver {
                id,
                is_private: false,
                signature: vec![],
            });
            std::iter::once(private).chain(public)
        })
        .collect();
    if receivers.is_empty() {
        return;
    }

    let expiry = headers
        .get("message-expiry")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|expiry| *expiry > 0)
        .unwrap_or_default();
    let message = state
        .publish_new(
            receivers,
            String::from_utf8_lossy(&body).into_owned(),
            expiry,
            MessageSender::Backend,
        )
        .await;
    info!(
        "Got message id={} receivers={:?} expiry={}",
        message.id.to_hex(),
        message.receivers,
        message.expiry
    );
}
