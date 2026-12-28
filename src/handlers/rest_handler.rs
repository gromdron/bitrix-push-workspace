use std::sync::Arc;

use axum::{
    body::{Body, Bytes},
    extract::{Query, State},
    http::{StatusCode, header},
    response::Response,
};

use crate::channel::{ChannelParseOptions, parse_channel_ids};
use crate::commands::{RequestContext, process_client_request};
use crate::models::BitrixRestQuery;
use crate::proto::bitrix::Response as ProtocolResponse;
use crate::protocol_error::ProtocolError;
use crate::response_codec::encode_binary;
use crate::state::AppState;

pub async fn rest_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<BitrixRestQuery>,
    body: Bytes,
) -> Response {
    let public_id = query
        .channel_id
        .as_deref()
        .and_then(|channels| {
            parse_channel_ids(
                channels,
                ChannelParseOptions {
                    verify_private: true,
                    check_signatures: state.check_signatures,
                },
                &state.signature,
            )
            .ok()
        })
        .and_then(|subscriptions| subscriptions.into_iter().find_map(|channel| channel.public));

    let result = process_client_request(&state, &body, RequestContext::untrusted(public_id)).await;
    command_http_response(result)
}

pub(crate) fn command_http_response(
    result: Result<Option<ProtocolResponse>, ProtocolError>,
) -> Response {
    match result {
        Ok(Some(response)) => handle_protocol_http_success(
            "application/octet-stream",
            Body::from(encode_binary(&response)),
        ),
        Ok(None) => handle_protocol_http_success("text/plain", Body::empty()),
        Err(error) => handle_protocol_http_error(error),
    }
}

pub(crate) fn handle_protocol_http_success(content_type: &'static str, body: Body) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .body(body)
        .expect("static protocol success headers are valid")
}

pub fn handle_protocol_http_error(error: ProtocolError) -> Response {
    Response::builder()
        .status(error.http_status())
        .header(header::CONTENT_TYPE, "text/plain")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .body(Body::from(error.body()))
        .expect("static protocol error headers are valid")
}
