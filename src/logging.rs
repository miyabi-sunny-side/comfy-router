use std::{env, io};
use tracing::level_filters::LevelFilter;

fn level(value: Option<&str>) -> LevelFilter {
    match value {
        Some("off") => LevelFilter::OFF,
        Some("error") => LevelFilter::ERROR,
        Some("warn") => LevelFilter::WARN,
        Some("debug") => LevelFilter::DEBUG,
        Some("trace") => LevelFilter::TRACE,
        _ => LevelFilter::INFO,
    }
}

pub fn init() {
    let filter = level(env::var("LOG_LEVEL").ok().as_deref());
    let _ = tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_max_level(filter)
        .with_target(false)
        .try_init();
}
