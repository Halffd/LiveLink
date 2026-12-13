//! `lvp` — standalone single-window LiveLink player (short form).
//!
//! Usage: `lvp [OPTIONS] [MEDIA] [SUBS] [EXTRA...]`
//! First positional arg = media, second = subtitle file, rest = playlist.
//! With no media, the native Rust video-library browser opens automatically;
//! press `d` to toggle it at any time. Same window and JSON control protocol
//! as `livelink player-ui`, without requiring the LiveLink server.

use clap::Parser;

#[derive(Parser)]
#[command(name = "lvp", about = "Standalone LiveLink player window")]
struct Args {
  #[arg(short, long, default_value = "config", help = "Config directory (screens, mpv, streamlink)")]
  config_dir: String,
  #[arg(short = 'P', long, default_value_t = livelink::DEFAULT_SERVER_PORT, help = "LiveLink server port for channel surfing (0 = none)")]
  port: u16,
  #[command(flatten)]
  player: livelink::cli::commands::PlayerUiCommand,
}

fn main() -> Result<(), String> {
  // Standalone windows are run by hand, so their diagnostics have to land
  // somewhere visible: without a subscriber, every tracing call in the
  // player (render failures, decode warnings, control-port drops, FBO
  // problems) is silently discarded and the window looks inexplicable.
  // RUST_LOG overrides the default, matching the server binary's behavior.
  let filter = tracing_subscriber::EnvFilter::try_from_default_env()
    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
  tracing_subscriber::fmt()
    .with_env_filter(filter)
    .with_target(true)
    .with_thread_ids(false)
    .init();

  let mut args = Args::parse();
  // `lvp` is the local-player entry point. With no media to play, open the
  // native Rust video library immediately; media arguments still go straight
  // to playback, and the library remains available with the `d` hotkey.
  let has_initial_media = args.player.media.is_some()
    || !args.player.url.is_empty()
    || args.player.dir.is_some()
    || args.player.playlist.is_some()
    || !args.player.extra.is_empty();
  if !has_initial_media {
    args.player.browser = true;
  }
  let config =
    livelink::config::ConfigLoader::with_base_path(&args.config_dir).load();
  // Port precedence: explicit `-P`, else `PORT` from the environment (the
  // `.env` the config loader reads), else the shared default. A server
  // started with `--port 3399` is only reachable when the window is told
  // the same number, so 3001 is not assumed blindly.
  let port = if args.port == livelink::DEFAULT_SERVER_PORT {
    std::env::var("PORT")
      .ok()
      .and_then(|p| p.trim().parse::<u16>().ok())
      .filter(|p| *p != 0)
      .unwrap_or(livelink::DEFAULT_SERVER_PORT)
  } else {
    args.port
  };
  let rt = tokio::runtime::Builder::new_current_thread()
    .enable_all()
    .build()
    .map_err(|e| format!("tokio runtime: {e}"))?;
  rt.block_on(livelink::cli::commands::run_player_window(
    &args.player,
    &config.player.screens,
    &config.streamlink.path,
    &config.mpv.path,
    &args.config_dir,
    port,
    config.player.daemon,
  ))
}
