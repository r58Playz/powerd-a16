use std::{path::PathBuf, time::Duration};

use anyhow::{Context, Result, bail};
use tokio::time::interval;

use crate::sysfs::{sysfs_exists, sysfs_filter, sysfs_read};

const PMIC_NAME: &str = "c448000.spmi:pmic@9:sensor@4700";
const BATTERY_NAME: &str = "qcom-battmgr-bat";

pub struct SampledBattery {
	pub samples: Vec<f64>,
	pub average_instantaneous_usage: f64,
	pub used_watt_hours: f64,
	pub remaining_watt_hours: f64,
}

impl SampledBattery {
	/// Estimated hours until empty at the average sampled usage
	pub fn estimated_hours_left(&self) -> Option<f64> {
		(self.average_instantaneous_usage > 0.0)
			.then(|| self.remaining_watt_hours / self.average_instantaneous_usage)
	}
}

pub async fn sample_battery_usage(duration: Duration, sample_cnt: usize) -> Result<SampledBattery> {
	let pmic_path = sysfs_filter(&PathBuf::from("class/hwmon"), true, |path, _| {
		let name = path.join("name");
		async move {
			sysfs_read::<String>(&name)
				.await
				.is_ok_and(|x| x == PMIC_NAME)
		}
	})
	.await
	.context("failed to find pmic sensor")?
	.into_iter()
	.next()
	.context("failed to find pmic sensor")?;

	let in0 = pmic_path.join("in0_input");
	let curr1 = pmic_path.join("curr1_input");

	if !sysfs_exists(&in0)
		.await
		.context("failed to check if in0_input exists")?
	{
		bail!("in0_input does not exist on pmic");
	}

	if !sysfs_exists(&curr1)
		.await
		.context("failed to check if curr1_input exists")?
	{
		bail!("curr1_input does not exist on pmic");
	}

	let mut interval = interval(duration);

	let duration_hrs: f64 = duration.as_secs_f64() / (60.0 * 60.0);

	let mut samples: Vec<f64> = Vec::with_capacity(sample_cnt);
	for _ in 0..sample_cnt {
		interval.tick().await;

		let in0_sample = sysfs_read::<f64>(&in0)
			.await
			.context("failed to read in0_input")?;
		let curr1_sample = sysfs_read::<f64>(&curr1)
			.await
			.context("failed to read curr1_input")?;

		let watts = in0_sample * curr1_sample / (1000.0 * 1000.0);
		samples.push(watts);
	}

	let energy_now = PathBuf::from("class/power_supply")
		.join(BATTERY_NAME)
		.join("energy_now");
	// energy_now is in µWh
	let remaining_watt_hours = sysfs_read::<f64>(&energy_now)
		.await
		.context("failed to read battery energy_now")?
		/ (1000.0 * 1000.0);

	Ok(SampledBattery {
		remaining_watt_hours,
		average_instantaneous_usage: samples.iter().sum::<f64>() / samples.len() as f64,
		used_watt_hours: samples.iter().map(|x| x * duration_hrs).sum(),
		samples,
	})
}
