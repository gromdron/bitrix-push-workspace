use axum::serve;
use chrono::Utc;
use log::LevelFilter;
use log::info;
use tokio::net::TcpListener;

mod app;
mod channel;
mod commands;
mod connections;
mod handlers;
mod history;
mod message_id;
mod models;
mod proto;
mod protocol_error;
mod response_codec;
mod settings;
mod signature;
mod state;

use settings::Settings;

#[tokio::main]
async fn main() {
    let settings = Settings::new().expect("Parse settings error");

    let log_level = settings.log.level.parse().unwrap_or(LevelFilter::Warn);
    let _ = fern::Dispatch::new()
        .format(|out, message, record| {
            out.finish(format_args!(
                "[{}][{}][{}] {}",
                Utc::now(),
                record.level(),
                record.target(),
                message
            ))
        })
        .level(log_level)
        .chain(std::io::stdout())
        .apply();

    let app_state = state::AppState::new(&settings);

    let app = app::build_router(app_state);

    let listener = TcpListener::bind(format!("0.0.0.0:{}", settings.general.port))
        .await
        .unwrap();

    info!(
        "starting HTTP server at http://0.0.0.0:{}",
        settings.general.port
    );
    serve(listener, app).await.unwrap();
}
