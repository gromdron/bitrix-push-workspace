use axum::{
    Json,
    body::Body,
    extract::{OriginalUri, Query, State},
    http::StatusCode,
    response::Response,
};
use chrono::Utc;
use log::debug;
use std::sync::Arc;

use crate::channel::{ChannelParseOptions, parse_channel_ids};
use crate::commands::{RequestContext, get_channel_stats};
use crate::handlers::rest_handler::{handle_protocol_http_error, handle_protocol_http_success};
use crate::models::{BitrixPubQuery, StatsResponse};
use crate::proto::bitrix::ChannelId;
use crate::response_codec::encode_text;
use crate::state::AppState;

pub async fn get_stats(
    State(state): State<Arc<AppState>>,
    uri: OriginalUri,
) -> Result<Json<StatsResponse>, StatusCode> {
    let history = state.history.read().await;
    let response = StatsResponse {
        now_time: Utc::now(),
        active_ws: state.subscriptions.websocket_count(),
        history_length: history.len(),
        total_channels: state.subscriptions.total_channels(),
    };
    debug!("Stats {:?}: {:?}", uri, response);
    Ok(Json(response))
}

pub async fn get_pub_stats(
    State(state): State<Arc<AppState>>,
    Query(query): Query<BitrixPubQuery>,
) -> Response {
    let channels = match parse_channel_ids(
        query.channel_id.as_deref().unwrap_or_default(),
        ChannelParseOptions {
            verify_private: false,
            check_signatures: state.check_signatures,
        },
        &state.signature,
    ) {
        Ok(channels) => channels,
        Err(error) => return handle_protocol_http_error(error),
    };
    let channels: Vec<ChannelId> = channels
        .into_iter()
        .map(|channel| ChannelId {
            id: channel.private.as_bytes().to_vec(),
            is_private: true,
            signature: vec![],
        })
        .collect();

    match get_channel_stats(&state, &channels, &RequestContext::trusted()) {
        Ok(response) => handle_protocol_http_success(
            "text/plain",
            Body::from(encode_text(&response, Utc::now())),
        ),
        Err(error) => handle_protocol_http_error(error),
    }
}
