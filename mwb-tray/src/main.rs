//! `better-mwb`           tray icon, starts the service if necessary
//! `better-mwb settings`  settings window
//! `better-mwb daemon`    the service, takes the arguments of lan-mouse
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg_attr(not(windows), allow(dead_code))]
mod model;
#[cfg_attr(not(windows), allow(dead_code))]
mod text;

#[cfg(windows)]
mod ipc;
#[cfg(windows)]
mod system;
#[cfg(windows)]
mod tray;
#[cfg(windows)]
mod window;

pub const APP_NAME: &str = "Better Mouse Without Borders";

#[cfg(windows)]
fn main() {
    lan_mouse::logging::init(env_logger::Env::default().filter_or("LAN_MOUSE_LOG_LEVEL", "info"));
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let result = if args.iter().any(|a| a == "daemon") {
        run_service()
    } else if let Some(i) = args.iter().position(|a| a == "settings") {
        args.remove(i);
        window::run()
    } else {
        tray::run(args)
    };
    if let Err(e) = result {
        log::error!("{e}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
fn run_service() -> Result<(), Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(tokio::task::LocalSet::new().run_until(async {
        let config = lan_mouse::config::Config::new()?;
        lan_mouse::service::Service::new(config).await?.run().await?;
        Ok(())
    }))
}

#[cfg(not(windows))]
fn main() {
    eprintln!("{APP_NAME} is only available for Windows, use lan-mouse instead");
}
