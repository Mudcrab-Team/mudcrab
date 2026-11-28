use engine::config::{ConfigAction, EngineConfig, HELP_TEXT};

/// Exit code for a command line the engine cannot use.
const EXIT_USAGE: i32 = 2;

fn panic_message(info: &std::panic::PanicHookInfo<'_>) -> String {
    if let Some(message) = info.payload().downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = info.payload().downcast_ref::<String>() {
        message.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

fn install_panic_exit_log() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .to_owned();
        let location = info
            .location()
            .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
            .unwrap_or_else(|| "unknown location".to_owned());
        let message = panic_message(info);
        if thread == "main" {
            bevy::log::error!(%thread, %location, %message, "engine exiting: panic on main thread at {location}: {message}");
            eprintln!("engine exiting: panic on main thread at {location}: {message}");
        } else {
            bevy::log::error!(%thread, %location, %message, "engine thread panic on {thread} at {location}: {message}");
            eprintln!("engine thread panic on {thread} at {location}: {message}");
        }
        previous(info);
    }));
}

/// Dispatch help, version, grass-tuning information and runtime commands.
fn main() -> color_eyre::Result<()> {
    color_eyre::install()?;
    install_panic_exit_log();
    match EngineConfig::from_env() {
        Ok(ConfigAction::Run(config)) => {
            if config.grass_tuning_info {
                if let Err(error) = config.validate_grass() {
                    eprintln!("error: {error}");
                    eprintln!("engine exiting: invalid grass options (exit code {EXIT_USAGE})");
                    std::process::exit(EXIT_USAGE);
                }
                let state =
                    engine::grass_tuning::GrassTuningState::for_info(config.grass_tuning.clone());
                let mut receipt = state.receipt();
                receipt["grass_snow_gate"] =
                    serde_json::json!(engine::grass::generation::MAJORITY_GRASS_SUPPORT);
                receipt["range"] = serde_json::json!({
                    "stream_radius": config.stream_radius,
                    "grass_radius": config.effective_grass_radius(),
                    "fade": config.effective_grass_fade(),
                    "cache_mib": config.grass_cache_mib,
                    "uploads_per_frame": config.grass_uploads_per_frame,
                });
                println!("{}", serde_json::to_string(&receipt)?);
                return Ok(());
            }
            match engine::run(*config) {
                Err(error) if error.downcast_ref::<engine::app::DeviceLost>().is_some() => {
                    eprintln!("error: {error}");
                    std::process::exit(i32::from(engine::app::EXIT_DEVICE_LOST));
                }
                result => result,
            }
        }
        Ok(ConfigAction::Help) => {
            print!("{HELP_TEXT}");
            Ok(())
        }
        Ok(ConfigAction::Version) => {
            println!("{}", shared::VERSION_LINE);
            Ok(())
        }
        Err(error) => {
            eprintln!("error: {error}");
            eprintln!("engine exiting: invalid command line (exit code {EXIT_USAGE})");
            std::process::exit(EXIT_USAGE);
        }
    }
}
