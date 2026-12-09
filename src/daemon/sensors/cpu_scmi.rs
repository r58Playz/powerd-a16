use std::{fmt::Display, path::PathBuf};

use anyhow::{Context, Result, bail};
use futures::future::try_join_all;
use serde::{Deserialize, Serialize};

use crate::{
	daemon::sensors::WriteErrors,
	sysfs::{sysfs_exists, sysfs_list, sysfs_read, sysfs_write},
};

pub struct ScmiCpuPolicyInfo {
	pub id: usize,

	pub governor: String,
	pub min_freq: usize,
	pub max_freq: usize,

	pub hw_min_freq: usize,
	pub hw_max_freq: usize,
	pub current_freq: usize,
}
impl ScmiCpuPolicyInfo {
	async fn read(id: usize) -> Result<Self> {
		let root = PathBuf::from(format!("devices/system/cpu/cpufreq/policy{id}"));

		if !sysfs_exists(&root).await? {
			bail!("policy with id {id} doesnt exist");
		}

		Ok(Self {
			id,

			governor: sysfs_read(&root.join("scaling_governor")).await?,
			min_freq: sysfs_read(&root.join("scaling_min_freq")).await?,
			max_freq: sysfs_read(&root.join("scaling_max_freq")).await?,

			hw_min_freq: sysfs_read(&root.join("cpuinfo_min_freq")).await?,
			hw_max_freq: sysfs_read(&root.join("cpuinfo_max_freq")).await?,
			current_freq: sysfs_read(&root.join("cpuinfo_cur_freq")).await?,
		})
	}

	async fn write(&self) -> Result<()> {
		let root = PathBuf::from(format!("devices/system/cpu/cpufreq/policy{}", self.id));
		let mut errors = WriteErrors::default();

		errors.add(sysfs_write(&root.join("scaling_governor"), &self.governor).await);
		errors.add(sysfs_write(&root.join("scaling_min_freq"), self.min_freq).await);
		errors.add(sysfs_write(&root.join("scaling_max_freq"), self.max_freq).await);
		errors.add(sysfs_write(&root.join("scaling_min_freq"), self.min_freq).await);
		errors.add(sysfs_write(&root.join("scaling_max_freq"), self.max_freq).await);

		errors.finish(&format!("cpu policy {}", self.id))
	}
}
impl Display for ScmiCpuPolicyInfo {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(
			f,
			"CPU policy {}: ({}-{} MHz), {:?} governor, {}-{}MHz -- currently at {}MHz",
			self.id,
			self.hw_min_freq / 1000,
			self.hw_max_freq / 1000,
			self.governor,
			self.min_freq / 1000,
			self.max_freq / 1000,
			self.current_freq / 1000
		)
	}
}

#[derive(Serialize, Deserialize)]
pub struct ScmiCpuPolicy {
	pub id: usize,

	pub governor: String,
	pub min_freq: usize,
	pub max_freq: usize,
}
impl ScmiCpuPolicy {
	pub fn apply(&self, info: &mut ScmiCpuPolicyInfo) {
		info.governor.clone_from(&self.governor);
		info.min_freq = self.min_freq;
		info.max_freq = self.max_freq;
	}
}
impl From<ScmiCpuPolicyInfo> for ScmiCpuPolicy {
	fn from(value: ScmiCpuPolicyInfo) -> Self {
		Self {
			id: value.id,

			governor: value.governor,
			min_freq: value.min_freq,
			max_freq: value.max_freq,
		}
	}
}

pub struct ScmiCpuInfo {
	pub boost: bool,
	pub policies: Vec<ScmiCpuPolicyInfo>,
}
impl ScmiCpuInfo {
	pub async fn read() -> Result<Self> {
		let root = PathBuf::from("devices/system/cpu/cpufreq");

		let policies = try_join_all(
			sysfs_list(&root, true, |x| x.starts_with("policy"))
				.await
				.context("failed to list policies")?
				.into_iter()
				.filter_map(|x| {
					x.strip_prefix("policy")
						.and_then(|x| x.parse::<usize>().ok())
				})
				.map(ScmiCpuPolicyInfo::read),
		)
		.await?;

		Ok(Self {
			policies,
			boost: sysfs_read::<usize>(&root.join("boost")).await? == 1,
		})
	}

	pub async fn write(&self) -> Result<()> {
		let mut errors = WriteErrors::default();

		errors.add(
			sysfs_write(
				&PathBuf::from("devices/system/cpu/cpufreq/boost"),
				if self.boost { 1 } else { 0 },
			)
			.await,
		);

		for policy in &self.policies {
			errors.add(policy.write().await);
		}

		errors.finish("scmi")
	}
}
impl Display for ScmiCpuInfo {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "Set of {} SCMI policies: boost ", self.policies.len())?;
		if self.boost {
			writeln!(f, "enabled")?;
		} else {
			writeln!(f, "disabled")?;
		}

		for policy in &self.policies {
			writeln!(f, "{policy}")?;
		}

		Ok(())
	}
}

#[derive(Serialize, Deserialize)]
pub struct ScmiCpu {
	pub boost: bool,
	pub policies: Vec<ScmiCpuPolicy>,
}
impl ScmiCpu {
	pub fn apply(&self, info: &mut ScmiCpuInfo) -> Result<()> {
		for policy in &self.policies {
			let target = info
				.policies
				.iter_mut()
				.find(|x| x.id == policy.id)
				.with_context(|| format!("no policy with id {}", policy.id))?;
			policy.apply(target);
		}

		info.boost = self.boost;

		Ok(())
	}
}
impl From<ScmiCpuInfo> for ScmiCpu {
	fn from(value: ScmiCpuInfo) -> Self {
		Self {
			policies: value.policies.into_iter().map(Into::into).collect(),
			boost: value.boost,
		}
	}
}
