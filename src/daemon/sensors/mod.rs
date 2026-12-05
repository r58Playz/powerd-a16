use std::fmt::{Display, Write};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::daemon::sensors::{
	cpu_scmi::{ScmiCpu, ScmiCpuInfo},
	fans_a16::A16FansConfig,
	gpu_qcom::{DevfreqGpu, DevfreqGpuInfo},
};

pub(super) use fans_a16::A16FanControl;

mod cpu_scmi;
mod fans_a16;
mod gpu_qcom;

#[derive(Default)]
pub struct WriteErrors(Vec<anyhow::Error>);
impl WriteErrors {
	pub fn add(&mut self, result: Result<()>) {
		if let Err(err) = result {
			self.0.push(err);
		}
	}

	pub fn finish(self, what: &str) -> Result<()> {
		if self.0.is_empty() {
			return Ok(());
		}

		let mut msg = format!("{what}: {} of the writes failed:", self.0.len());
		for err in &self.0 {
			// alternate Display flattens the anyhow context chain onto one line
			let _ = write!(msg, "\n  - {err:#}");
		}

		bail!(msg)
	}
}

pub struct SensorsInfo {
	pub scmi: ScmiCpuInfo,
	pub devfreq_gpu: Vec<DevfreqGpuInfo>,
}
impl SensorsInfo {
	pub async fn read() -> Result<Self> {
		Ok(Self {
			scmi: ScmiCpuInfo::read()
				.await
				.context("failed to read scmi cpu info")?,
			devfreq_gpu: DevfreqGpuInfo::read_all()
				.await
				.context("failed to read devfreq gpu info")?,
		})
	}

	pub async fn write(&self) -> Result<()> {
		let mut errors = WriteErrors::default();

		errors.add(self.scmi.write().await);

		for gpu in &self.devfreq_gpu {
			errors.add(gpu.write().await);
		}

		errors.finish("sensors")
	}
}
impl Display for SensorsInfo {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{}", self.scmi)?;
		for gpu in &self.devfreq_gpu {
			write!(f, "{}", gpu)?;
		}

		Ok(())
	}
}

#[derive(Serialize, Deserialize)]
pub struct Sensors {
	pub scmi: ScmiCpu,
	pub devfreq_gpu: Vec<DevfreqGpu>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub a16_fans: Option<A16FansConfig>,
}
impl Sensors {
	pub fn apply(&self, info: &mut SensorsInfo) -> Result<()> {
		self.scmi.apply(&mut info.scmi)?;

		for gpu in &self.devfreq_gpu {
			let gpu_info = info
				.devfreq_gpu
				.iter_mut()
				.find(|x| x.id == gpu.id)
				.context("failed to find devfreq_gpu")?;
			gpu.apply(gpu_info).context("failed to apply devfreq_gpu")?;
		}

		Ok(())
	}
}
impl From<SensorsInfo> for Sensors {
	fn from(value: SensorsInfo) -> Self {
		Self {
			scmi: value.scmi.into(),
			devfreq_gpu: value.devfreq_gpu.into_iter().map(Into::into).collect(),
			a16_fans: None,
		}
	}
}
