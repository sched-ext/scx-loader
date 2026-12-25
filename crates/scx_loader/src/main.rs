// SPDX-License-Identifier: GPL-2.0
//
// Copyright (c) 2024 Vladislav Nepogodin <vnepogodin@cachyos.org>

// This software may be used and distributed according to the terms of the
// GNU General Public License version 2.

#![allow(clippy::unused_self)]
#![allow(clippy::cast_possible_wrap)]

mod logger;

use scx_loader::dbus::LoaderClientProxy;
use scx_loader::{SchedMode, SchedName, SupportedSched, config};

use std::process::ExitStatus;
use std::process::Stdio;
use std::sync::Arc;

use anyhow::Context;
use anyhow::Result;
use clap::Parser;
use sysinfo::System;
use tokio::process::Child;
use tokio::process::Command;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::mpsc::UnboundedSender;
use tokio::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, DropGuard};
use zbus::Connection;
use zbus::interface;
use zbus::message::Header;
use zbus_polkit::policykit1::{AuthorityProxy, CheckAuthorizationFlags, Subject};

/// Travels with a request to run a scheduler and is dropped once that request
/// is over: the scheduler exited, was stopped, or couldn't be started.
type RunGuard = DropGuard;

#[derive(Debug)]
enum ScxMessage {
    /// Quit the `scx_loader`
    Quit,
    /// Stop the scheduler, if any
    StopSched,
    /// Start the scheduler with the given mode
    StartSched((SchedName, SchedMode, RunGuard)),
    /// Start the scheduler with the given scx arguments
    StartSchedArgs((SchedName, Vec<String>, RunGuard)),
    /// Switch to another scheduler with the given mode
    SwitchSched((SchedName, SchedMode, RunGuard)),
    /// Switch to another scheduler with the given scx arguments
    SwitchSchedArgs((SchedName, Vec<String>, RunGuard)),
    /// Restart the currently running scheduler with original configuration
    RestartSched((SchedName, Option<Vec<String>>, SchedMode, RunGuard)),
}

#[derive(Debug)]
enum RunnerMessage {
    /// Switch to another scheduler with the given scx arguments
    Switch((SchedName, Vec<String>, RunGuard)),
    /// Start the scheduler with the given scx arguments
    Start((SchedName, Vec<String>, RunGuard)),
    /// Stop the scheduler, if any
    Stop,
    /// Restart the currently running scheduler with same arguments
    Restart((SchedName, Vec<String>, RunGuard)),
}

struct ScxLoader {
    current_scx: Option<SchedName>,
    current_mode: SchedMode,
    current_args: Option<Vec<String>>,
    /// Cancelled when the `RunGuard` of the current scheduler is dropped
    run_ended: CancellationToken,
    channel: UnboundedSender<ScxMessage>,
    // Store default configuration from config file
    default_sched: Option<SchedName>,
    default_mode: SchedMode,
    // Full config, kept around so clients can query which modes are actually
    // configured for a given scheduler (see `scheduler_modes`).
    config: config::Config,
}

#[derive(Parser, Debug)]
#[clap(author, version, about, long_about = None)]
struct Args {
    #[clap(long, short, action)]
    auto: bool,
}

const ROOT_ACTION_ID: &str = "org.scx.loader.manage-schedulers";

impl ScxLoader {
    /// A loader with no scheduler running, sending its requests to `channel`.
    fn new(config: config::Config, channel: UnboundedSender<ScxMessage>) -> Self {
        Self {
            current_scx: None,
            current_mode: SchedMode::Auto,
            current_args: None,
            run_ended: CancellationToken::new(),
            channel,
            default_sched: config.default_sched.clone(),
            default_mode: config.default_mode.unwrap_or(SchedMode::Auto),
            config,
        }
    }

    /// Rejects a custom scheduler name the config doesn't define. Any name
    /// of the right form deserializes, so every method taking one checks it.
    fn check_known_sched(&self, scx_name: &SchedName) -> zbus::fdo::Result<()> {
        if config::is_known_sched(&self.config, scx_name) {
            Ok(())
        } else {
            Err(zbus::fdo::Error::InvalidArgs(format!(
                "{} is not supported",
                scx_name.as_str()
            )))
        }
    }

    /// Returns the scheduler that is running, if any. A scheduler can exit on
    /// its own, e.g. when the kernel ejects it, so `current_scx` isn't enough.
    fn running_scx(&self) -> Option<&SchedName> {
        self.current_scx
            .as_ref()
            .filter(|_| !self.run_ended.is_cancelled())
    }

    fn check_not_running(&self) -> zbus::fdo::Result<()> {
        if let Some(scx_name) = self.running_scx() {
            return Err(zbus::fdo::Error::Failed(format!(
                "{} is already running",
                scx_name.as_str()
            )));
        }
        Ok(())
    }

    /// Records the scheduler that is about to run. The returned guard goes
    /// with the request.
    fn set_current(
        &mut self,
        scx_name: SchedName,
        mode: SchedMode,
        args: Option<Vec<String>>,
    ) -> RunGuard {
        self.current_scx = Some(scx_name);
        self.current_mode = mode;
        self.current_args = args;
        self.run_ended = CancellationToken::new();
        self.run_ended.clone().drop_guard()
    }
}

#[interface(name = "org.scx.Loader")]
impl ScxLoader {
    /// Get currently running scheduler, in case non is running return "unknown"
    #[zbus(property)]
    fn current_scheduler(&self) -> String {
        if let Some(current_scx) = self.running_scx() {
            let current_scx = current_scx.as_str();
            log::debug!("called {current_scx:?}");
            current_scx.into()
        } else {
            "unknown".into()
        }
    }

    /// Get scheduler mode
    #[zbus(property)]
    fn scheduler_mode(&self) -> SchedMode {
        if self.running_scx().is_some() {
            self.current_mode
        } else {
            SchedMode::Auto
        }
    }

    /// Get arguments used for currently running scheduler
    #[zbus(property)]
    fn current_scheduler_args(&self) -> Vec<String> {
        if self.running_scx().is_some() {
            self.current_args.clone().unwrap_or_default()
        } else {
            Vec::new()
        }
    }

    /// Get list of supported schedulers: the built-in ones, then the custom
    /// ones defined in the config
    #[zbus(property)]
    fn supported_schedulers(&self) -> Vec<String> {
        let builtin = [
            "scx_beerland",
            "scx_bpfland",
            "scx_cake",
            "scx_cosmos",
            "scx_eevdf",
            "scx_flash",
            "scx_flow",
            "scx_forge",
            "scx_lavd",
            "scx_mlfq",
            "scx_pandemonium",
            "scx_p2dq",
            "scx_tickless",
            "scx_rburst",
            "scx_reevdf",
            "scx_rlocal",
            "scx_rvtime",
            "scx_rusty",
        ];
        builtin
            .into_iter()
            .map(String::from)
            .chain(config::get_custom_sched_names(&self.config))
            .collect()
    }

    /// Get the default scheduler configured in config file, returns "unknown" if not set
    #[zbus(property)]
    fn default_scheduler(&self) -> String {
        if let Some(default_scx) = &self.default_sched {
            default_scx.as_str().into()
        } else {
            "unknown".into()
        }
    }

    /// Get the default scheduler mode configured in config file
    #[zbus(property)]
    fn default_mode(&self) -> SchedMode {
        self.default_mode
    }

    /// Get supported modes for the particular scx scheduler
    #[allow(clippy::needless_pass_by_value)]
    fn scheduler_modes(&self, scx_name: SchedName) -> zbus::fdo::Result<Vec<SchedMode>> {
        self.check_known_sched(&scx_name)?;
        Ok(config::get_configured_modes(&self.config, &scx_name))
    }

    /// Get all arguments for all modes of scx scheduler
    #[allow(clippy::needless_pass_by_value)]
    fn scheduler_mode_args(
        &self,
        scx_name: SchedName,
    ) -> zbus::fdo::Result<Vec<(SchedMode, Vec<String>)>> {
        self.check_known_sched(&scx_name)?;
        Ok(config::get_all_mode_args(&self.config, &scx_name))
    }

    async fn start_scheduler(
        &mut self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] hdr: Header<'_>,
        scx_name: SchedName,
        sched_mode: SchedMode,
    ) -> zbus::fdo::Result<()> {
        self.check_known_sched(&scx_name)?;
        check_authorization_inter(conn, &hdr, ROOT_ACTION_ID).await?;
        self.check_not_running()?;
        log::info!("starting {scx_name:?} with mode {sched_mode:?}..");

        let guard = self.set_current(scx_name.clone(), sched_mode, None);
        let _ = self
            .channel
            .send(ScxMessage::StartSched((scx_name, sched_mode, guard)));

        Ok(())
    }

    async fn start_scheduler_with_args(
        &mut self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] hdr: Header<'_>,
        scx_name: SchedName,
        scx_args: Vec<String>,
    ) -> zbus::fdo::Result<()> {
        self.check_known_sched(&scx_name)?;
        check_authorization_inter(conn, &hdr, ROOT_ACTION_ID).await?;
        self.check_not_running()?;
        log::info!("starting {scx_name:?} with args {scx_args:?}..");

        // reset mode to auto
        let guard = self.set_current(scx_name.clone(), SchedMode::Auto, Some(scx_args.clone()));
        let _ = self
            .channel
            .send(ScxMessage::StartSchedArgs((scx_name, scx_args, guard)));

        Ok(())
    }

    async fn switch_scheduler(
        &mut self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] hdr: Header<'_>,
        scx_name: SchedName,
        sched_mode: SchedMode,
    ) -> zbus::fdo::Result<()> {
        self.check_known_sched(&scx_name)?;
        check_authorization_inter(conn, &hdr, ROOT_ACTION_ID).await?;
        log::info!("switching {scx_name:?} with mode {sched_mode:?}..");

        let guard = self.set_current(scx_name.clone(), sched_mode, None);
        let _ = self
            .channel
            .send(ScxMessage::SwitchSched((scx_name, sched_mode, guard)));

        Ok(())
    }

    async fn switch_scheduler_with_args(
        &mut self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] hdr: Header<'_>,
        scx_name: SchedName,
        scx_args: Vec<String>,
    ) -> zbus::fdo::Result<()> {
        self.check_known_sched(&scx_name)?;
        check_authorization_inter(conn, &hdr, ROOT_ACTION_ID).await?;
        log::info!("switching {scx_name:?} with args {scx_args:?}..");

        // reset mode to auto
        let guard = self.set_current(scx_name.clone(), SchedMode::Auto, Some(scx_args.clone()));
        let _ = self
            .channel
            .send(ScxMessage::SwitchSchedArgs((scx_name, scx_args, guard)));

        Ok(())
    }

    async fn stop_scheduler(
        &mut self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] hdr: Header<'_>,
    ) -> zbus::fdo::Result<()> {
        check_authorization_inter(conn, &hdr, ROOT_ACTION_ID).await?;
        if let Some(current_scx) = &self.current_scx {
            let scx_name = current_scx.as_str();

            log::info!("stopping {scx_name:?}..");
            let _ = self.channel.send(ScxMessage::StopSched);
            self.current_scx = None;
            self.current_args = None;
        }

        Ok(())
    }

    async fn restart_scheduler(
        &mut self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] hdr: Header<'_>,
    ) -> zbus::fdo::Result<()> {
        check_authorization_inter(conn, &hdr, ROOT_ACTION_ID).await?;
        if let Some(scx_name) = self.running_scx().cloned() {
            log::info!("restarting {:?}..", scx_name.as_str());
            let (mode, args) = (self.current_mode, self.current_args.clone());
            let guard = self.set_current(scx_name.clone(), mode, args.clone());
            let _ = self
                .channel
                .send(ScxMessage::RestartSched((scx_name, args, mode, guard)));

            Ok(())
        } else {
            Err(zbus::fdo::Error::Failed(
                "No scheduler is currently running to restart".to_string(),
            ))
        }
    }

    /// Restore the default scheduler configured in config file
    async fn restore_default(
        &mut self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] hdr: Header<'_>,
    ) -> zbus::fdo::Result<()> {
        check_authorization_inter(conn, &hdr, ROOT_ACTION_ID).await?;

        if let Some(default_scx) = self.default_sched.clone() {
            let mode = self.default_mode;
            log::info!(
                "restoring default scheduler {:?} with mode {mode:?}..",
                default_scx.as_str()
            );

            let guard = self.set_current(default_scx.clone(), mode, None);
            let _ = self
                .channel
                .send(ScxMessage::SwitchSched((default_scx, mode, guard)));

            Ok(())
        } else {
            Err(zbus::fdo::Error::Failed(
                "No default scheduler is configured".to_string(),
            ))
        }
    }
}

// Monitors CPU utilization and enables scx_lavd when utilization of any CPUs is > 90%
async fn monitor_cpu_util() -> Result<()> {
    let mut system = System::new_all();
    let mut running_sched: Option<Child> = None;
    let mut cpu_above_threshold_since: Option<Instant> = None;
    let mut cpu_below_threshold_since: Option<Instant> = None;

    let high_utilization_threshold = 90.0;
    let low_utilization_threshold_duration = Duration::from_secs(30);
    let high_utilization_trigger_duration = Duration::from_secs(5);

    loop {
        system.refresh_cpu_all();

        let any_cpu_above_threshold = system
            .cpus()
            .iter()
            .any(|cpu| cpu.cpu_usage() > high_utilization_threshold);

        if any_cpu_above_threshold {
            if cpu_above_threshold_since.is_none() {
                cpu_above_threshold_since = Some(Instant::now());
            }

            if cpu_above_threshold_since.unwrap().elapsed() > high_utilization_trigger_duration {
                if running_sched.is_none() {
                    log::info!("CPU Utilization exceeded 90% for 5 seconds, starting scx_lavd");

                    let scx_name = SupportedSched::Lavd.as_str();
                    running_sched = Some(
                        Command::new(scx_name)
                            .spawn()
                            .expect("Failed to start scx_lavd"),
                    );
                }

                cpu_below_threshold_since = None;
            }
        } else {
            cpu_above_threshold_since = None;

            if cpu_below_threshold_since.is_none() {
                cpu_below_threshold_since = Some(Instant::now());
            }

            if cpu_below_threshold_since.unwrap().elapsed() > low_utilization_threshold_duration
                && let Some(mut running_sched_loc) = running_sched.take()
            {
                log::info!(
                    "CPU utilization dropped below 90% for more than 30 seconds, exiting latency-aware scheduler"
                );
                running_sched_loc
                    .kill()
                    .await
                    .expect("Failed to kill scx_lavd");
                let lavd_exit_status = running_sched_loc
                    .wait()
                    .await
                    .expect("Failed to wait on scx_lavd");
                log::info!("scx_lavd exited with status: {lavd_exit_status}");
            }
        }

        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    // initialize the logger
    logger::init_logger().expect("Failed to initialize logger");

    let args = Args::parse();

    // initialize the config
    let config = config::init_config().context("Failed to initialize config")?;

    // If --auto is passed, start scx_loader as a standard background process
    // that swaps schedulers out automatically
    // based on CPU utilization without registering a dbus interface.
    if args.auto {
        log::info!("Starting scx_loader monitor as standard process without dbus interface");
        monitor_cpu_util().await?;
        return Ok(());
    }

    log::info!("Starting as dbus interface");
    // setup channel
    let (channel, rx) = tokio::sync::mpsc::unbounded_channel::<ScxMessage>();

    let channel_clone = channel.clone();
    ctrlc::set_handler(move || {
        log::info!("shutting down..");
        let _ = channel_clone.send(ScxMessage::Quit);
    })
    .context("Error setting Ctrl-C handler")?;

    // register dbus interface
    let connection = Connection::system().await?;
    connection
        .object_server()
        .at(
            "/org/scx/Loader",
            ScxLoader::new(config.clone(), channel.clone()),
        )
        .await?;

    connection.request_name("org.scx.Loader").await?;

    // if user set default scheduler, then start it
    if let Some(default_sched) = &config.default_sched {
        log::info!("Starting default scheduler: {default_sched:?}");

        let default_mode = config.default_mode.unwrap_or(SchedMode::Auto);

        let loader_client = LoaderClientProxy::new(&connection).await?;
        loader_client
            .switch_scheduler_by_name(default_sched, default_mode)
            .await?;
    }

    // run worker/receiver loop
    worker_loop(config, rx).await?;

    Ok(())
}

async fn worker_loop(
    config: config::Config,
    mut receiver: UnboundedReceiver<ScxMessage>,
) -> Result<()> {
    // setup channel for scheduler runner
    let (runner_tx, runner_rx) = tokio::sync::mpsc::channel::<RunnerMessage>(1);

    let runner_config = config.clone();
    let run_sched_future =
        tokio::spawn(async move { handle_child_process(&runner_config, runner_rx).await });

    // prepare future for tokio
    tokio::pin!(run_sched_future);

    loop {
        // handle each future here
        let msg = tokio::select! {
            msg = receiver.recv() => {
                match msg {
                    None => return Ok(()),
                    Some(m) => m,
                }
            }
            res = &mut run_sched_future => {
                log::info!("Sched future finished");
                let _ = res?;
                continue;
            }
        };
        log::debug!("Got msg : {msg:?}");

        match msg {
            ScxMessage::Quit => return Ok(()),
            ScxMessage::StopSched => {
                log::info!("Got event to stop scheduler!");

                // send stop message to the runner
                runner_tx.send(RunnerMessage::Stop).await?;
            }
            ScxMessage::StartSched((scx_sched, sched_mode, guard)) => {
                log::info!("Got event to start scheduler!");

                // get scheduler args for the mode
                let args = config::get_scx_flags_for_mode(&config, &scx_sched, sched_mode);
                if config::mode_lacks_args(&config, &scx_sched, sched_mode) {
                    log::warn!(
                        "starting {scx_sched:?} in {sched_mode:?} mode, but no mode-specific arguments are configured; the scheduler will run with its own defaults"
                    );
                }

                // send message with scheduler and asociated args to the runner
                runner_tx
                    .send(RunnerMessage::Start((scx_sched, args, guard)))
                    .await?;
            }
            ScxMessage::StartSchedArgs((scx_sched, sched_args, guard)) => {
                log::info!("Got event to start scheduler with args!");

                // send message with scheduler and asociated args to the runner
                runner_tx
                    .send(RunnerMessage::Start((scx_sched, sched_args, guard)))
                    .await?;
            }
            ScxMessage::SwitchSched((scx_sched, sched_mode, guard)) => {
                log::info!("Got event to switch scheduler!");

                // get scheduler args for the mode
                let args = config::get_scx_flags_for_mode(&config, &scx_sched, sched_mode);
                if config::mode_lacks_args(&config, &scx_sched, sched_mode) {
                    log::warn!(
                        "switching {scx_sched:?} to {sched_mode:?} mode, but no mode-specific arguments are configured; the scheduler will run with its own defaults"
                    );
                }

                // send message with scheduler and asociated args to the runner
                runner_tx
                    .send(RunnerMessage::Switch((scx_sched, args, guard)))
                    .await?;
            }
            ScxMessage::SwitchSchedArgs((scx_sched, sched_args, guard)) => {
                log::info!("Got event to switch scheduler with args!");

                // send message with scheduler and asociated args to the runner
                runner_tx
                    .send(RunnerMessage::Switch((scx_sched, sched_args, guard)))
                    .await?;
            }
            ScxMessage::RestartSched((scx_sched, current_args, current_mode, guard)) => {
                log::info!("Got event to restart scheduler!");

                // Determine the arguments to use for restart
                let args = if let Some(args) = current_args {
                    // Use custom arguments if they were set
                    args
                } else {
                    // Use mode-based arguments
                    if config::mode_lacks_args(&config, &scx_sched, current_mode) {
                        log::warn!(
                            "restarting {scx_sched:?} in {current_mode:?} mode, but no mode-specific arguments are configured; the scheduler will run with its own defaults"
                        );
                    }
                    config::get_scx_flags_for_mode(&config, &scx_sched, current_mode)
                };

                // send restart message to the runner
                runner_tx
                    .send(RunnerMessage::Restart((scx_sched, args, guard)))
                    .await?;
            }
        }
    }
}

async fn handle_child_process(
    config: &config::Config,
    mut rx: tokio::sync::mpsc::Receiver<RunnerMessage>,
) -> Result<()> {
    let mut task: Option<tokio::task::JoinHandle<Result<Option<ExitStatus>>>> = None;
    let mut cancel_token = Arc::new(CancellationToken::new());

    while let Some(message) = rx.recv().await {
        match message {
            // `check_not_running` refuses a start while a scheduler runs, so at
            // most a task that has already ended is left to clean up here
            RunnerMessage::Start((scx_sched, sched_args, guard))
            | RunnerMessage::Switch((scx_sched, sched_args, guard)) => {
                let Some(program) = sched_program(config, &scx_sched) else {
                    continue;
                };

                // stop the sched if its running
                stop_scheduler(&mut task, &mut cancel_token).await;

                // overwise start scheduler
                let handle = start_scheduler(program, sched_args, cancel_token.clone(), guard);
                task = Some(handle);
                log::debug!("Scheduler started");
            }
            RunnerMessage::Stop => {
                stop_scheduler(&mut task, &mut cancel_token).await;
            }
            RunnerMessage::Restart((scx_sched, sched_args, guard)) => {
                log::info!("Got event to restart scheduler!");
                let Some(program) = sched_program(config, &scx_sched) else {
                    continue;
                };

                // stop the sched if its running
                stop_scheduler(&mut task, &mut cancel_token).await;

                // restart scheduler with the same configuration
                let handle = start_scheduler(program, sched_args, cancel_token.clone(), guard);
                task = Some(handle);
                log::debug!("Scheduler restarted");
            }
        }
    }

    Ok(())
}

/// Returns the program to run for `scx_sched`, see `config::get_sched_program`.
fn sched_program(config: &config::Config, scx_sched: &SchedName) -> Option<String> {
    let program = config::get_sched_program(config, scx_sched);
    if program.is_none() {
        log::error!("{} is not defined in the config", scx_sched.as_str());
    }
    program
}

/// Start the scheduler with the given arguments
fn start_scheduler(
    program: String,
    args: Vec<String>,
    cancel_token: Arc<CancellationToken>,
    guard: RunGuard,
) -> tokio::task::JoinHandle<Result<Option<ExitStatus>>> {
    // Ensure the child process exit is handled correctly in the runtime
    tokio::spawn(async move {
        let _guard = guard;
        let mut retries = 0u32;
        let max_retries = 5u32;

        let mut last_status: Option<ExitStatus> = None;

        while retries < max_retries {
            let child = spawn_scheduler(&program, args.clone());

            let mut failed = false;
            if let Ok(mut child) = child {
                tokio::select! {
                    status = child.wait() => {
                        let status = status.expect("child process encountered an error");
                        last_status = Some(status);
                        if !status.success() {
                            failed = true;
                        }
                        log::debug!("Child process exited with status: {status:?}");
                    }

                    () = cancel_token.cancelled() => {
                        log::debug!("Received cancellation signal");
                        // Send SIGINT
                        if let Some(child_id) = child.id() {
                            nix::sys::signal::kill(
                                nix::unistd::Pid::from_raw(child_id as i32),
                                nix::sys::signal::SIGINT,
                            ).context("Failed to send termination signal to the child")?;
                        }
                        let status = child.wait().await.expect("child process encountered an error");
                        last_status = Some(status);
                        break;
                    }
                };
            } else {
                log::debug!("Failed to spawn child process");
                failed = true;
            }

            // retrying if failed, otherwise exit
            if !failed {
                break;
            }

            retries += 1;
            log::error!("Failed to start scheduler (attempt {retries}/{max_retries})");
        }

        Ok(last_status)
    })
}

/// Starts the scheduler as a child process and returns child object to manage lifecycle by the
/// caller.
fn spawn_scheduler(program: &str, args: Vec<String>) -> Result<Child> {
    log::info!("starting {program} command");

    let mut cmd = Command::new(program);
    // set arguments
    cmd.args(args);

    // by default child IO handles are inherited from parent process

    // pipe stdin of child proc to /dev/null
    cmd.stdin(Stdio::null());

    // spawn process
    Ok(cmd.spawn()?)
}

async fn stop_scheduler(
    task: &mut Option<tokio::task::JoinHandle<Result<Option<ExitStatus>>>>,
    cancel_token: &mut Arc<CancellationToken>,
) {
    if let Some(task) = task.take() {
        log::debug!("Stopping already running scheduler..");
        cancel_token.cancel();
        let status = task.await;
        log::debug!("Scheduler was stopped with status: {status:?}");
        // Create a new cancellation token
        *cancel_token = Arc::new(CancellationToken::new());
    }
}

async fn check_authorization(
    connection: &Connection,
    header: &Header<'_>,
    action_id: &str,
) -> anyhow::Result<()> {
    log::debug!("Checking auth");
    let proxy = AuthorityProxy::new(connection).await?;

    let subject = Subject::new_for_message_header(header).expect("Failed to create polkit subject");
    let auth_result = proxy
        .check_authorization(
            &subject,
            action_id,
            &std::collections::HashMap::new(),
            CheckAuthorizationFlags::ALLOW_USER_INTERACTION,
            "",
        )
        .await?;
    if !auth_result.is_authorized {
        anyhow::bail!("Not allowed!");
    }
    log::debug!("Auth allowed");

    Ok(())
}

async fn check_authorization_inter(
    connection: &Connection,
    header: &Header<'_>,
    action_id: &str,
) -> zbus::fdo::Result<()> {
    if let Err(auth_err) = check_authorization(connection, header, action_id).await {
        return Err(zbus::fdo::Error::Failed(auth_err.to_string()));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loader_running(scx_sched: SupportedSched) -> (ScxLoader, RunGuard) {
        let (channel, _) = tokio::sync::mpsc::unbounded_channel();
        let mut loader = ScxLoader::new(config::get_default_config(), channel);
        let guard = loader.set_current(
            scx_sched.into(),
            SchedMode::Gaming,
            Some(vec!["-v".to_owned()]),
        );
        (loader, guard)
    }

    #[tokio::test]
    async fn scheduler_that_exits_is_not_reported_as_running() {
        let (loader, guard) = loader_running(SupportedSched::Rusty);
        assert_eq!(loader.current_scheduler(), "scx_rusty");
        assert!(loader.check_not_running().is_err());

        let token = Arc::new(CancellationToken::new());
        // exits with an error at once, on every retry
        let task = start_scheduler("false".to_owned(), vec![], token, guard);
        task.await.unwrap().unwrap();

        assert_eq!(loader.current_scheduler(), "unknown");
        assert_eq!(loader.scheduler_mode(), SchedMode::Auto);
        assert!(loader.current_scheduler_args().is_empty());
        assert!(loader.check_not_running().is_ok());
    }

    #[test]
    fn end_of_the_previous_scheduler_leaves_the_new_one_alone() {
        let (mut loader, old) = loader_running(SupportedSched::Rusty);
        let _new = loader.set_current(SupportedSched::Lavd.into(), SchedMode::Auto, None);
        drop(old);
        assert_eq!(loader.current_scheduler(), "scx_lavd");
    }
}
