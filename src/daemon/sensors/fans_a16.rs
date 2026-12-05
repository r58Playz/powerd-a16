use std::{
	cmp::max,
	path::{Path, PathBuf},
	sync::Arc,
	time::Duration,
};

use anyhow::{Context, Result, bail};
use futures::future::try_join_all;
use log::{error, trace};
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::{
	select,
	sync::watch,
	time::{MissedTickBehavior, interval, sleep},
};

use crate::{
	daemon::sensors::WriteErrors,
	sysfs::{sysfs_filter, sysfs_read, sysfs_write},
};

async fn get_fan_path() -> Result<PathBuf> {
	sysfs_filter(Path::new("class/hwmon"), true, |path, _| {
		let name = path.join("name");
		async move {
			sysfs_read::<String>(&name)
				.await
				.is_ok_and(|name| name == "asus_glymur_ec")
		}
	})
	.await
	.context("failed to get fan hwmon")?
	.into_iter()
	.next()
	.context("failed to get fan hwmon")
}

struct ResolvedFanTempRegion {
	name: String,
	sensors: Vec<PathBuf>,
	curve: Vec<A16FanCurveSection>,
}

async fn resolve_regions(regions: &[A16FanTempRegion]) -> Result<Vec<ResolvedFanTempRegion>> {
	let mut out = Vec::with_capacity(regions.len());
	let root = Path::new("class/thermal");

	if regions.is_empty() {
		bail!("no regions found");
	}

	for region in regions {
		let sensor_type = &region.sensor_type;
		let sensors = sysfs_filter(root, true, |path, filename| {
			let type_path = filename
				.starts_with("thermal_zone")
				.then(|| path.join("type"));
			async move {
				let Some(type_path) = type_path else {
					return false;
				};
				sysfs_read::<String>(&type_path)
					.await
					.is_ok_and(|name| sensor_type.is_match(&name))
			}
		})
		.await
		.context("failed to resolve sensors")?;

		if sensors.is_empty() {
			bail!("no sensors for region name {:?}", region.name);
		}

		if region.curve.len() < 2 {
			bail!("fan curve too small for region {:?}", region.name);
		}

		let mut curve = region.curve.clone();
		curve.sort_by_key(|x| x.temp);

		if curve.windows(2).any(|w| w[0].temp == w[1].temp) {
			bail!("fan curve contains duplicate temperatures");
		}

		out.push(ResolvedFanTempRegion {
			name: region.name.clone(),
			sensors: sensors.into_iter().map(|path| path.join("temp")).collect(),
			curve,
		});
	}

	Ok(out)
}

struct FanTaskConfig {
	path: PathBuf,
	regions: Vec<ResolvedFanTempRegion>,
}

async fn fans_task(
	mut config: Arc<FanTaskConfig>,
	mut configs: watch::Receiver<Option<Arc<FanTaskConfig>>>,
) -> Result<()> {
	fn interpolate(temp: f64, curve: &[A16FanCurveSection]) -> u8 {
		let first = curve.first().unwrap();
		let last = curve.last().unwrap();

		if temp <= first.temp as f64 {
			return first.pwm;
		}

		if temp >= last.temp as f64 {
			return last.pwm;
		}

		for [a, b] in curve.array_windows::<2>() {
			if temp <= b.temp as f64 {
				let ratio = (temp - a.temp as f64) / (b.temp - a.temp) as f64;

				let pwm = a.pwm as f64 + (b.pwm as f64 - a.pwm as f64) * ratio;

				return pwm.round().clamp(0.0, 255.0) as u8;
			}
		}

		last.pwm
	}

	async fn poll(
		path: &Path,
		regions: &[ResolvedFanTempRegion],
		prev: Option<&[f64]>,
	) -> Result<Vec<f64>> {
		const RISING_FILTER: f64 = 0.8;
		const LOWERING_FILTER: f64 = 0.1;

		let mut temp_list = Vec::with_capacity(regions.len());
		let mut fan_pwm = 0u8;

		for (index, region) in regions.iter().enumerate() {
			let temps = try_join_all(region.sensors.iter().map(|x| sysfs_read::<u32>(x)))
				.await
				.context("failed to read temps")?;

			let max_temp = f64::from(*temps.iter().max().context("no temps found")?);
			let last_temp = prev
				.and_then(|prev| prev.get(index))
				.copied()
				.unwrap_or(max_temp);

			let filtered_temp = last_temp
				+ (if max_temp > last_temp {
					RISING_FILTER
				} else {
					LOWERING_FILTER
				}) * (max_temp - last_temp);
			let pwm = interpolate(filtered_temp, &region.curve);

			fan_pwm = max(fan_pwm, pwm);

			trace!(
				"region {:?}: max_temp {max_temp} last_temp {last_temp} filtered_temp {filtered_temp} pwm {pwm}",
				region.name
			);

			temp_list.push(filtered_temp);
		}

		sysfs_write(&path.join("pwm1"), fan_pwm)
			.await
			.context("failed to write fan speed")?;
		sysfs_write(&path.join("pwm2"), fan_pwm)
			.await
			.context("failed to write fan speed")?;

		Ok(temp_list)
	}

	sysfs_write(&config.path.join("pwm1_enable"), 1)
		.await
		.context("failed to enable pwm1")?;
	sysfs_write(&config.path.join("pwm2_enable"), 1)
		.await
		.context("failed to enable pwm2")?;

	let mut interval = interval(Duration::from_secs(1));
	interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
	let mut last_temps: Option<Vec<f64>> = None;
	loop {
		select! {
			biased;
			changed = configs.changed() => {
				if changed.is_err() {
					return Ok(());
				}
				let Some(next) = configs.borrow_and_update().clone() else {
					return Ok(());
				};
				if next.path != config.path {
					return Ok(());
				}
				config = next;
				last_temps = None;
			}
			_ = interval.tick() => {}
		}
		last_temps = Some(
			poll(&config.path, &config.regions, last_temps.as_deref())
				.await
				.context("failed to poll fans")?,
		);
	}
}

async fn supervise(mut configs: watch::Receiver<Option<Arc<FanTaskConfig>>>) {
	while configs.has_changed().is_ok() {
		let current = configs.borrow_and_update().clone();
		let Some(config) = current else {
			if configs.changed().await.is_err() {
				break;
			}
			continue;
		};

		let task = tokio::spawn(fans_task(config.clone(), configs.clone()));
		let result = task.await;
		let mut errors = WriteErrors::default();
		errors.add(sysfs_write(&config.path.join("pwm1_enable"), 2).await);
		errors.add(sysfs_write(&config.path.join("pwm2_enable"), 2).await);
		if let Err(err) = errors.finish("restore automatic fan control") {
			error!("{err:#}");
		}

		match result {
			Ok(Ok(())) => continue,
			Ok(Err(err)) => error!("fan task failed: {err:#}"),
			Err(err) => error!("fan task failed: {err}"),
		}

		sleep(Duration::from_secs(1)).await;
	}
}

pub struct A16FanControl {
	configs: watch::Sender<Option<Arc<FanTaskConfig>>>,
}

impl A16FanControl {
	pub fn start() -> Self {
		let (configs, rx) = watch::channel(None);
		tokio::spawn(supervise(rx));
		Self { configs }
	}

	pub async fn apply(&self, config: Option<&A16FansConfig>) -> Result<()> {
		let config = match config.filter(|config| config.active_control) {
			Some(config) => Some(Arc::new(FanTaskConfig {
				path: get_fan_path().await?,
				regions: resolve_regions(&config.regions)
					.await
					.context("failed to resolve fan regions")?,
			})),
			None => None,
		};
		self.configs.send(config).context("fan supervisor exited")
	}
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct A16FanCurveSection {
	/// will trigger if max temp of the sensor group is above temp
	pub temp: u32,
	pub pwm: u8,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct A16FanTempRegion {
	pub name: String,
	#[serde(with = "serde_regex")]
	pub sensor_type: Regex,
	pub curve: Vec<A16FanCurveSection>,
}

#[derive(Serialize, Deserialize)]
pub struct A16FansConfig {
	pub active_control: bool,
	#[serde(default)]
	pub regions: Vec<A16FanTempRegion>,
}
