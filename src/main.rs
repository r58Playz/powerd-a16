#![feature(try_blocks)]

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Parser;
use log::LevelFilter;

use crate::{
	daemon::{
		run,
		sensors::{Sensors, SensorsInfo},
	},
	messaging::{DaemonMessage, send_message},
};

mod daemon;
mod messaging;
mod sysfs;

#[derive(Parser)]
/// Zenbook A16 cooling/CPU tweaking tool
enum Cli {
	/// Print current info
	Info,
	/// Apply configuration
	///
	/// This will override automatic profile management if using the daemon
	Apply {
		/// Configuration name
		name: String,
	},
	/// Reload profiles
	Reload,
	/// Restore automatic profile management
	Restore,
	/// Dump current info as a configuration
	Dump,
	/// Run daemon
	Daemon {
		/// Path to configuration
		config: PathBuf,
	},
}

#[tokio::main]
async fn main() -> Result<()> {
	env_logger::builder()
		.filter_level(LevelFilter::Debug)
		.parse_default_env()
		.init();

	let args = Cli::parse();

	match args {
		Cli::Info => send_message(DaemonMessage::Info)?,
		Cli::Apply { name } => send_message(DaemonMessage::Apply { name })?,
		Cli::Restore => send_message(DaemonMessage::Restore)?,
		Cli::Reload => send_message(DaemonMessage::Reload)?,
		Cli::Daemon { config } => {
			run(config).await?;
		}
		Cli::Dump => {
			let info = SensorsInfo::read()
				.await
				.context("failed to read sensors")?;
			let config = Sensors::from(info);
			println!(
				"{}",
				serde_json::to_string_pretty(&config).context("failed to serialize")?
			);
		}
	}

	Ok(())
}
