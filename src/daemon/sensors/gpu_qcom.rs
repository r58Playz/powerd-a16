use std::{fmt::Display, path::PathBuf};

use anyhow::{Context, Result, bail};
use futures::future::try_join_all;
use serde::{Deserialize, Serialize};

use crate::{
	daemon::sensors::WriteErrors,
	sysfs::{sysfs_exists, sysfs_list, sysfs_read, sysfs_write},
};

pub struct DevfreqGpuInfo {
	pub id: String,

	pub governor: String,
	pub min_freq: usize,
	pub max_freq: usize,

	pub hw_min_freq: usize,
	pub hw_max_freq: usize,
	pub current_freq: usize,
}
impl DevfreqGpuInfo {
	async fn read(id: String) -> Result<Self> {
		let root = PathBuf::from(format!("class/devfreq/{id}.gpu"));

		if !sysfs_exists(&root).await? {
			bail!("gpu devfreq with id {id:?} doesnt exist");
		}

		let available_freqs = sysfs_read::<String>(&root.join("available_frequencies"))
			.await
			.context("failed to read available_frequencies")?;
		let mut available_freqs = available_freqs.split(" ");
		let (hw_min_freq, hw_max_freq) = (
			available_freqs
				.next()
				.context("no min freq")?
				.parse::<usize>()
				.context("invalid min freq")?,
			available_freqs
				.last()
				.context("no max freq")?
				.parse::<usize>()
				.context("invalid max freq")?,
		);

		Ok(Self {
			id,

			governor: sysfs_read(&root.join("governor")).await?,
			min_freq: sysfs_read(&root.join("min_freq")).await?,
			max_freq: sysfs_read(&root.join("max_freq")).await?,

			hw_min_freq,
			hw_max_freq,
			current_freq: sysfs_read(&root.join("cur_freq")).await?,
		})
	}

	pub async fn read_all() -> Result<Vec<Self>> {
		try_join_all(
			sysfs_list(&PathBuf::from("class/devfreq"), true, |x| {
				x.ends_with(".gpu")
			})
			.await
			.context("failed to list policies")?
			.into_iter()
			.filter_map(|x| x.strip_suffix(".gpu").map(|x| x.to_string()))
			.map(Self::read),
		)
		.await
	}

	pub async fn write(&self) -> Result<()> {
		let root = PathBuf::from(format!("class/devfreq/{}.gpu", self.id));
		let mut errors = WriteErrors::default();

		errors.add(sysfs_write(&root.join("governor"), &self.governor).await);
		errors.add(sysfs_write(&root.join("min_freq"), self.min_freq).await);
		errors.add(sysfs_write(&root.join("max_freq"), self.max_freq).await);

		errors.finish(&format!("gpu devfreq id {:?}", self.id))
	}
}
impl Display for DevfreqGpuInfo {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(
			f,
			"Devfreq GPU {}: ({}-{} MHz), {:?} governor, {}-{}MHz -- currently at {}MHz",
			self.id,
			self.hw_min_freq / 1000000,
			self.hw_max_freq / 1000000,
			self.governor,
			self.min_freq / 1000000,
			self.max_freq / 1000000,
			self.current_freq / 1000000
		)
	}
}

#[derive(Serialize, Deserialize)]
pub struct DevfreqGpu {
	pub id: String,

	pub governor: String,
	pub min_freq: usize,
	pub max_freq: usize,
}
impl DevfreqGpu {
	pub fn apply(&self, info: &mut DevfreqGpuInfo) -> Result<()> {
		info.governor.clone_from(&self.governor);
		info.min_freq = self.min_freq;
		info.max_freq = self.max_freq;

		Ok(())
	}
}
impl From<DevfreqGpuInfo> for DevfreqGpu {
	fn from(value: DevfreqGpuInfo) -> Self {
		Self {
			id: value.id,

			governor: value.governor,
			min_freq: value.min_freq,
			max_freq: value.max_freq,
		}
	}
}
