use ruffle_core::config::NetworkingAccessMode;
use ruffle_core::tag_utils::movie_from_path;
use ruffle_core::{FloatDuration, PlayerBuilder};
use std::env;
use std::path::PathBuf;
use tracing_subscriber::EnvFilter;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let swf_path = args
        .next()
        .map(PathBuf::from)
        .ok_or("usage: avm2_trace_runner <movie.swf> [ticks]")?;
    let ticks = args
        .next()
        .map(|value| value.to_string_lossy().parse::<usize>())
        .transpose()?
        .unwrap_or(10);

    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .without_time()
        .init();

    let movie = movie_from_path(swf_path, None)?;
    let player = PlayerBuilder::new()
        .with_movie(movie)
        .with_autoplay(true)
        .with_allow_networking(NetworkingAccessMode::None)
        .build();

    let mut player = player.lock().map_err(|_| "Ruffle player lock poisoned")?;
    for _ in 0..ticks {
        player.tick(FloatDuration::from_millis(1000.0 / 30.0));
    }

    Ok(())
}
