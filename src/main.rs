#![feature(try_blocks)]

use std::{path::PathBuf, time::Duration};

use anyhow::{Context, Result};
use clap::Parser;
use log::LevelFilter;

use crate::{
	batmon::sample_battery_usage,
	daemon::{
		run,
		sensors::{Sensors, SensorsInfo},
	},
	messaging::{DaemonMessage, send_message},
};

mod batmon;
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
	/// Sample PMIC battery
	SampleBattery {
		#[clap(default_value_t = 30)]
		samples: usize,
	},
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
		Cli::SampleBattery { samples } => {
			let sampled = sample_battery_usage(Duration::from_secs(1), samples)
				.await
				.context("failed to sample")?;

			println!(
				"Average sampled battery usage: {:.2} W",
				sampled.average_instantaneous_usage
			);
			println!("Battery drained: {:.2} Wh", sampled.used_watt_hours);
			println!("Battery remaining: {:.2} Wh", sampled.remaining_watt_hours);
			match sampled.estimated_hours_left() {
				Some(hours) => {
					let mins = (hours * 60.0).round() as u64;
					println!("Estimated time left: {}h {:02}m", mins / 60, mins % 60);
				}
				None => println!("Estimated time left: unknown"),
			}

			print!("Samples: ");
			for sample in sampled.samples {
				print!("{sample:.2} ");
			}
			println!();
		}
	}

	Ok(())
}
