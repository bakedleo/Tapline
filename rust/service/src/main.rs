//! TaplineService.exe: the Windows service which receives AirPlay.
//!
//! ```text
//! TaplineService                    started by Windows
//! TaplineService --console [SECONDS]  runs in the console until Ctrl+C
//! TaplineService --install          registers the service (as administrator)
//! TaplineService --uninstall        removes it
//! TaplineService --call METHOD [JSON]  asks the running service
//! TaplineService --video-test FOLDER [SECONDS]  the video experiment, see video_test.rs
//! ```

mod host;
mod links;
mod logging;
mod network;
mod obs_feed;
mod paths;
mod receiver;
mod receivers;
mod settings;
mod shared_memory;
mod song;
mod song_server;
mod updates;
mod video;
mod video_test;
mod windows_service;

use std::error::Error;
use std::process::ExitCode;
use std::time::Duration;
use tapline_ipc::{PIPE_NAME, RpcClient};

fn call(method: &str, params: Option<&str>) -> Result<(), Box<dyn Error>> {
    let params = serde_json::from_str(params.unwrap_or("{}"))?;
    let client = RpcClient::connect(PIPE_NAME, Duration::from_secs(2), |_, _| {})
        .map_err(|e| format!("can't connect to the Tapline service: {e}"))?;
    println!("{:#}", client.call(method, params)?);
    Ok(())
}

fn run(args: &[&str]) -> Result<ExitCode, Box<dyn Error>> {
    match args {
        [] => windows_service::run()
            .map_err(|e| format!("This is the Tapline service. Use --console to run it here. ({e})"))?,
        ["--console"] => windows_service::run_console(None)?,
        ["--console", seconds] => {
            windows_service::run_console(Some(Duration::from_secs(seconds.parse()?)))?;
        }
        ["--install"] => {
            windows_service::install()?;
            println!("The service is installed.");
        }
        ["--uninstall"] => {
            windows_service::uninstall()?;
            println!("The service is removed.");
        }
        // (the installer: does this program start here?)
        ["--check"] => {}
        // (both are run by the updates, see there)
        ["--update-service"] => updates::installer::run()?,
        ["--apply-update", action, installer, version] => {
            if !updates::installer::apply(action, installer, version) {
                return Ok(ExitCode::FAILURE);
            }
        }
        ["--video-test", folder] => video_test::run(folder.as_ref(), None, None)?,
        ["--video-test", folder, seconds] => {
            video_test::run(folder.as_ref(), Some(Duration::from_secs(seconds.parse()?)), None)?;
        }
        // (for the simulated phone, tools/sender.mjs: a place in this PC which counts as the internet)
        ["--video-test", folder, seconds, server] => {
            let time = Duration::from_secs(seconds.parse()?);
            video_test::run(folder.as_ref(), Some(time), Some((*server).into()))?;
        }
        ["--call", method] => call(method, None)?,
        ["--call", method, params] => call(method, Some(params))?,
        _ => {
            eprintln!(
                "usage: TaplineService [--console [SECONDS] | --install | --uninstall | --call METHOD [JSON]]"
            );
            return Ok(ExitCode::from(2));
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    run(&args).unwrap_or_else(|e| {
        eprintln!("{e}");
        ExitCode::FAILURE
    })
}
