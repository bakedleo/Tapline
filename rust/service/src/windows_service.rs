//! The Windows service: running as one, installing and removing it.

use crate::host::Host;
use crate::{logging, paths};
use std::ffi::OsString;
use std::process::Command;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::{Duration, Instant};
use tapline_ipc::edition::PRODUCT;
use windows_service::service::{
    ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept, ServiceDependency,
    ServiceErrorControl, ServiceExitCode, ServiceFailureActions, ServiceFailureResetPeriod, ServiceInfo,
    ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult, ServiceStatusHandle};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{Error, Result, define_windows_service, service_dispatcher};

const DESCRIPTION: &str =
    "Receives AirPlay 1 and 2 audio, plays it on this PC and feeds the Tapline AirPlay source in OBS Studio.";

define_windows_service!(ffi_main, service_main);

/// Returns when the service has stopped; an error if Windows hasn't started the program as a service.
pub fn run() -> Result<()> {
    service_dispatcher::start(PRODUCT, ffi_main)
}

fn report(handle: ServiceStatusHandle, state: ServiceState, error: u32) {
    let is_pending = matches!(state, ServiceState::StartPending | ServiceState::StopPending);
    let status = ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: match state {
            ServiceState::Running => ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
            _ => ServiceControlAccept::empty(),
        },
        exit_code: match error {
            0 => ServiceExitCode::Win32(0),
            error => ServiceExitCode::ServiceSpecific(error),
        },
        checkpoint: 0,
        wait_hint: if is_pending { Duration::from_secs(10) } else { Duration::ZERO },
        process_id: None,
    };
    if let Err(e) = handle.set_service_status(status) {
        log::error!("can't report the state of the service: {e}");
    }
}

fn service_main(_: Vec<OsString>) {
    logging::init("service", false);
    let (stop, stopped) = channel();
    let handler = move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            let _ = stop.send(());
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let handle = match service_control_handler::register(PRODUCT, handler) {
        Ok(handle) => handle,
        Err(e) => return log::error!("can't register the service: {e}"),
    };
    report(handle, ServiceState::StartPending, 0);
    match Host::start(false) {
        Ok(host) => {
            report(handle, ServiceState::Running, 0);
            let _ = stopped.recv();
            report(handle, ServiceState::StopPending, 0);
            drop(host);
            report(handle, ServiceState::Stopped, 0);
        }
        Err(e) => {
            log::error!("the service failed: {e}");
            report(handle, ServiceState::Stopped, 1);
        }
    }
}

/// Registers the service, and gives its account the data folder. As administrator.
pub fn install() -> Result<()> {
    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )?;
    let account = format!(r"NT SERVICE\{PRODUCT}");
    let info = ServiceInfo {
        name: PRODUCT.into(),
        display_name: format!("{PRODUCT} AirPlay Receiver").into(),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: std::env::current_exe().map_err(Error::Winapi)?,
        launch_arguments: Vec::new(),
        dependencies: ["AudioSrv", "Dnscache"].map(|name| ServiceDependency::Service(name.into())).into(),
        account_name: Some(account.clone().into()),
        account_password: None,
    };
    let service = manager.create_service(&info, ServiceAccess::CHANGE_CONFIG | ServiceAccess::START)?;
    service.set_description(DESCRIPTION)?;
    service.set_delayed_auto_start(true)?;
    let restart = |seconds| ServiceAction {
        action_type: ServiceActionType::Restart,
        delay: Duration::from_secs(seconds),
    };
    service.update_failure_actions(ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(86_400)),
        reboot_msg: None,
        command: None,
        actions: Some(vec![restart(5), restart(10), restart(60)]),
    })?;

    // (the account may not be allowed to read the settings of the released version itself)
    let settings = paths::settings_file();
    if let Some(released) = paths::released_settings_file().filter(|file| file.exists() && !settings.exists())
    {
        std::fs::copy(released, &settings).map_err(Error::Winapi)?;
    }
    let grant = Command::new("icacls")
        .arg(paths::data_dir())
        .args(["/grant", &format!("{account}:(OI)(CI)M"), "/T", "/Q"])
        .status();
    match grant {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(Error::Winapi(std::io::Error::other(format!("icacls: {status}")))),
        Err(e) => Err(Error::Winapi(e)),
    }
}

/// Stops and removes the service. Its data stays.
pub fn uninstall() -> Result<()> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    let access = ServiceAccess::STOP | ServiceAccess::QUERY_STATUS | ServiceAccess::DELETE;
    let service = manager.open_service(PRODUCT, access)?;
    if service.query_status()?.current_state != ServiceState::Stopped {
        let _ = service.stop();
        let start = Instant::now();
        while service.query_status()?.current_state != ServiceState::Stopped
            && start.elapsed() < Duration::from_secs(15)
        {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    service.delete()
}

/// In a console, until Ctrl+C or, for tests, the end of `for_time`.
pub fn run_console(for_time: Option<Duration>) -> std::io::Result<()> {
    logging::init("service-console", true);
    let (stop, stopped) = channel();
    ctrlc::set_handler(move || {
        let _ = stop.send(());
    })
    .map_err(std::io::Error::other)?;
    let _host = Host::start(true)?;
    log::info!("Ctrl+C stops it");
    match for_time {
        None => {
            let _ = stopped.recv();
        }
        Some(time) => {
            if stopped.recv_timeout(time) == Err(RecvTimeoutError::Timeout) {
                log::info!("the time is over");
            }
        }
    }
    Ok(())
}
