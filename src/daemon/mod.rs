use std::{os::unix::net::UnixListener as StdUnixListener, path::PathBuf, time::Duration};

use anyhow::{Context, Result, bail};
use log::{error, warn};
use serde::Deserialize;
use tokio::{
	fs,
	io::{AsyncReadExt, AsyncWriteExt},
	net::{UnixListener, UnixStream},
	task::JoinSet,
};

use crate::{
	batmon::sample_battery_usage,
	daemon::{
		profile::{DefaultsConfig, PpdConfig, ProfileRef, ProfileState, ProfileStateSender},
		sensors::SensorsInfo,
	},
	messaging::{DaemonMessage, socket_addr},
};

mod battery_state;
mod ppd;
pub mod profile;
pub mod sensors;

#[derive(Deserialize)]
pub struct Config {
	pub profile_dir: PathBuf,
	pub ppd: PpdConfig,
	pub defaults: DefaultsConfig,
}

async fn handle_connection(mut stream: UnixStream, profile_tx: ProfileStateSender) -> Result<()> {
	let mut request = Vec::new();
	stream
		.read_to_end(&mut request)
		.await
		.context("failed to read daemon message")?;
	let message: DaemonMessage =
		serde_json::from_slice(&request).context("failed to parse daemon message")?;

	match message {
		DaemonMessage::Info => {
			let state = profile_tx.get_state().await.context("failed to get state");
			let state = match state {
				Ok(state) => state,
				Err(err) => {
					stream
						.write_all(format!("failed to get state: {err:?}\n").as_bytes())
						.await
						.context("failed to send response")?;
					return Ok(());
				}
			};

			let info = SensorsInfo::read()
				.await
				.context("failed to read sensor state");
			let info = match info {
				Ok(info) => info,
				Err(err) => {
					stream
						.write_all(format!("failed to get info: {err:?}\n").as_bytes())
						.await
						.context("failed to send response")?;
					return Ok(());
				}
			};

			stream
				.write_all(format!("Effective PPD profile: {:?}\n", state.active_ppd).as_bytes())
				.await
				.context("failed to send response")?;

			for hold in state.holds {
				stream
					.write_all(format!("Hold id {}: {:?}\n", hold.id, hold.profile).as_bytes())
					.await
					.context("failed to send response")?;
			}
			stream
				.write_all(format!("Manual profile: {:?}\n", state.manual).as_bytes())
				.await
				.context("failed to send response")?;
			stream
				.write_all(
					format!(
						"Battery state: {:?} profile: {:?}\n",
						state.battery_state, state.battery_state_profile
					)
					.as_bytes(),
				)
				.await
				.context("failed to send response")?;

			stream
				.write_all(format!("{info}\n").as_bytes())
				.await
				.context("failed to send response")?;
		}
		DaemonMessage::Apply { name } => {
			let ret = profile_tx
				.set_manual_profile(Some(ProfileRef::Name(name)))
				.await;
			if let Err(err) = ret {
				stream
					.write_all(format!("failed to set manual profile: {err:?}\n").as_bytes())
					.await
					.context("failed to send response")?;
			}
		}
		DaemonMessage::Restore => {
			let ret = profile_tx.set_manual_profile(None).await;
			if let Err(err) = ret {
				stream
					.write_all(format!("failed to restore manual profile: {err:?}\n").as_bytes())
					.await
					.context("failed to send response")?;
			}
		}
		DaemonMessage::SampleBattery {
			samples,
			interval_ms,
			verbose,
		} => {
			// done here and not in the CLI because the SPEL energy counters are root-only
			let report =
				match sample_battery_usage(Duration::from_millis(interval_ms), samples).await {
					Ok(sampled) => sampled.report(verbose),
					Err(err) => format!("failed to sample battery: {err:#}\n"),
				};
			stream
				.write_all(report.as_bytes())
				.await
				.context("failed to send response")?;
		}
		DaemonMessage::Reload => {
			let ret = profile_tx.notify_profile_dir_changed().await;
			if let Err(err) = ret {
				stream
					.write_all(format!("failed to reload profiles: {err:?}\n").as_bytes())
					.await
					.context("failed to send response")?;
			}
		}
	}

	Ok(())
}

async fn listen(listener: UnixListener, profile_tx: ProfileStateSender) -> Result<()> {
	loop {
		let (stream, _) = listener
			.accept()
			.await
			.context("failed to accept connection")?;
		let profile_tx = profile_tx.clone();
		tokio::spawn(async move {
			if let Err(err) = handle_connection(stream, profile_tx).await {
				warn!("daemon connection failed: {err:#}");
			}
		});
	}
}

pub async fn run(config: PathBuf) -> Result<()> {
	let config = serde_json::from_str::<Config>(
		&fs::read_to_string(config)
			.await
			.context("failed to read config")?,
	)
	.context("failed to parse config")?;

	let listener =
		StdUnixListener::bind_addr(&socket_addr()?).context("failed to bind daemon socket")?;
	listener
		.set_nonblocking(true)
		.context("failed to set daemon socket nonblocking")?;
	let listener = UnixListener::from_std(listener).context("failed to register daemon socket")?;

	let mut set = JoinSet::new();
	let (task, profile_tx, profile_rx) =
		ProfileState::start(config.profile_dir, config.ppd, config.defaults)
			.await
			.context("failed to start profile task")?;

	set.spawn({
		let tx = profile_tx.clone();
		async move {
			if let Err(err) = listen(listener, tx).await {
				error!("daemon socket task failed!! {err:?}");
			}
		}
	});

	set.spawn({
		let tx = profile_tx.clone();
		async move {
			if let Err(err) = battery_state::watch_battery(tx).await {
				error!("battery watch task failed!! {err:?}");
			}
		}
	});

	set.spawn(async move {
		if let Err(err) = task.await {
			error!("profile task failed!! {err:?}");
		}
	});

	set.spawn({
		let profile_tx = profile_tx.clone();
		let profile_rx = profile_rx.clone();
		async move {
			if let Err(err) = ppd::run(profile_tx, profile_rx).await {
				error!("ppd task failed!! {err:?}");
			}
		}
	});

	let _ = set.join_next().await;
	bail!("a task exited");
}
