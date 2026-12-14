use std::{
	fmt::Write,
	future::ready,
	io,
	path::{Path, PathBuf},
	time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use futures::future::try_join_all;
use tokio::time::{MissedTickBehavior, interval, sleep};

use crate::sysfs::{sysfs_exists, sysfs_filter, sysfs_read};

const PMIC_NAME: &str = "c448000.spmi:pmic@9:sensor@4700";
const BATTERY_NAME: &str = "qcom-battmgr-bat";

/// powercap zones of the Qualcomm SPEL driver are named `qcom-spel:<id>[:<id>...]`. The kernel
/// registers `sys` > `soc` > every other zone.
const SPEL_ZONE_PREFIX: &str = "qcom-spel:";
/// The kernel nests these under `soc`, but they are not part of it. Measured on this laptop in 4
/// runs, `soc` equals cl0+cl1+cl2+igpu+mmcx+infra to within 0.01 W, while `wlan` alone is several
/// times `soc`. They are separate rails next to `soc`, so report them as its siblings.
const OUTSIDE_SOC: [&str; 2] = ["dram", "wlan"];
/// Intervals shorter than this are too noisy to derive a per-tick peak power from.
const SPEL_MIN_PEAK_DT: Duration = Duration::from_millis(10);
/// The daemon does the sampling for any local user that can reach its socket, so bound it.
const MAX_SAMPLES: usize = 100_000;
const MAX_TOTAL_DURATION: Duration = Duration::from_secs(10 * 60);
/// The PMIC battery sensor only refreshes about once a second, and the very first reading is taken
/// while this process is still starting up (and `sudo` has just run): it showed 12-18 W in every
/// run and became the reported "max". Wait for a refresh before measuring anything.
const SENSOR_SETTLE: Duration = Duration::from_millis(1200);

pub struct SubsystemUsage {
	pub name: String,
	/// 1 = whole system, 2 = `soc` and the rails beside it, 3 = rail inside `soc`
	pub depth: usize,
	/// Average power over the whole sampling window, in watts
	pub average: f64,
	/// Highest power seen over a single sampling tick, in watts
	pub peak: f64,
}

pub struct SampledBattery {
	pub samples: Vec<f64>,
	pub average_instantaneous_usage: f64,
	pub min: f64,
	pub median: f64,
	pub max: f64,
	pub used_watt_hours: f64,
	pub remaining_watt_hours: f64,
	/// Per-subsystem power from the SPEL energy counters. Empty if they couldn't be read, in which
	/// case `subsystems_note` says why.
	pub subsystems: Vec<SubsystemUsage>,
	pub subsystems_note: Option<String>,
}

impl SampledBattery {
	/// Estimated hours until empty at the average sampled usage
	pub fn estimated_hours_left(&self) -> Option<f64> {
		(self.average_instantaneous_usage > 0.0)
			.then(|| self.remaining_watt_hours / self.average_instantaneous_usage)
	}

	/// The full text `powerd sample-battery` prints.
	pub fn report(&self, verbose: bool) -> String {
		let mut out = String::new();

		let _ = writeln!(
			out,
			"Average sampled battery usage: {:.2} W",
			self.average_instantaneous_usage
		);
		let _ = writeln!(
			out,
			"Min / median / max: {:.2} / {:.2} / {:.2} W",
			self.min, self.median, self.max
		);
		let _ = writeln!(out, "Battery drained: {:.2} Wh", self.used_watt_hours);
		let _ = writeln!(
			out,
			"Battery remaining: {:.2} Wh",
			self.remaining_watt_hours
		);
		match self.estimated_hours_left() {
			Some(hours) => {
				let mins = (hours * 60.0).round() as u64;
				let _ = writeln!(out, "Estimated time left: {}h {:02}m", mins / 60, mins % 60);
			}
			None => out.push_str("Estimated time left: unknown\n"),
		}

		if let Some(note) = &self.subsystems_note {
			let _ = writeln!(out, "\nSubsystem breakdown unavailable: {note}");
		} else if !self.subsystems.is_empty() {
			let _ = writeln!(out, "\n{}", self.subsystem_report(verbose));
		}

		if verbose {
			out.push_str("Samples: ");
			for sample in &self.samples {
				let _ = write!(out, "{sample:.2} ");
			}
			out.push('\n');
		}

		out
	}

	pub fn subsystem_report(&self, verbose: bool) -> String {
		fn row(out: &mut String, label: &str, watts: f64, battery: f64, peak: Option<f64>) {
			let percent = if battery > 0.0 {
				watts / battery * 100.0
			} else {
				0.0
			};
			let _ = write!(out, "  {label:<38} {watts:>6.2} W {percent:>6.1}%");
			if let Some(peak) = peak {
				let _ = write!(out, "   peak {peak:>6.2} W");
			}
			out.push('\n');
		}

		let battery = self.average_instantaneous_usage;
		let mut out = String::from("Power by subsystem (SPEL energy counters):\n");

		for usage in &self.subsystems {
			let label = format!(
				"{}{}",
				"  ".repeat(usage.depth.saturating_sub(1)),
				usage.name
			);
			row(
				&mut out,
				&label,
				usage.average,
				battery,
				verbose.then_some(usage.peak),
			);
		}

		if let Some(sys) = self.subsystems.iter().find(|x| x.depth == 1) {
			let listed: Vec<_> = self.subsystems.iter().filter(|x| x.depth == 2).collect();
			if !listed.is_empty() {
				let label = format!(
					"  unlisted (sys - {})",
					listed
						.iter()
						.map(|x| x.name.as_str())
						.collect::<Vec<_>>()
						.join(" - ")
				);
				let unlisted = sys.average - listed.iter().map(|x| x.average).sum::<f64>();
				row(&mut out, &label, unlisted, battery, None);
			}

			row(
				&mut out,
				"other (battery - sys)",
				battery - sys.average,
				battery,
				None,
			);
		}

		out
	}
}

/// Counter difference accounting for the hardware counter wrapping at `max_range`.
fn energy_delta(prev: u64, cur: u64, max_range: u64) -> u64 {
	if cur >= prev {
		cur - prev
	} else {
		max_range.saturating_sub(prev).saturating_add(cur)
	}
}

struct SpelZone {
	name: String,
	depth: usize,
	energy: PathBuf,
	/// µJ at which the energy counter wraps around
	max_range_uj: u64,
	last_uj: Option<u64>,
	total_uj: u64,
	peak_watts: f64,
}

/// Integrates the SPEL powercap energy counters (µJ) into per-subsystem average/peak power.
struct SpelSampler {
	zones: Vec<SpelZone>,
	last_read: Option<Instant>,
	elapsed: Duration,
}

impl SpelSampler {
	/// Finds the SPEL zones. Their `energy_uj` is root-only, so reading it is what can fail, and
	/// that only happens at the first `sample`.
	async fn start() -> Result<Self> {
		let paths = sysfs_filter(Path::new("class/powercap"), true, |_, name| {
			ready(name.starts_with(SPEL_ZONE_PREFIX))
		})
		.await
		.context("failed to list powercap zones")?;

		if paths.is_empty() {
			bail!("no qcom-spel powercap zones found (is the qcom_spel driver loaded?)");
		}

		let zones = try_join_all(paths.into_iter().map(|path| async move {
			let depth = path
				.file_name()
				.and_then(|x| x.to_str())
				.map_or(0, |x| x.matches(':').count());
			let name = sysfs_read::<String>(&path.join("name"))
				.await
				.context("failed to read powercap zone name")?;
			let max_range_uj = sysfs_read::<u64>(&path.join("max_energy_range_uj"))
				.await
				.with_context(|| format!("failed to read max energy range of zone {name:?}"))?;

			Ok::<_, anyhow::Error>(SpelZone {
				energy: path.join("energy_uj"),
				name,
				depth,
				max_range_uj,
				last_uj: None,
				total_uj: 0,
				peak_watts: 0.0,
			})
		}))
		.await?;

		Ok(Self {
			zones,
			last_read: None,
			elapsed: Duration::ZERO,
		})
	}

	/// The first call only takes the baseline; each later call accounts the energy used since the
	/// previous one.
	async fn sample(&mut self) -> Result<()> {
		let now = Instant::now();
		let readings = try_join_all(
			self.zones
				.iter()
				.map(|zone| sysfs_read::<u64>(&zone.energy)),
		)
		.await
		.context("failed to read SPEL energy counters")?;

		let dt = self.last_read.map(|last| now.duration_since(last));
		for (zone, uj) in self.zones.iter_mut().zip(readings) {
			if let Some(prev) = zone.last_uj {
				let delta = energy_delta(prev, uj, zone.max_range_uj);
				zone.total_uj = zone.total_uj.saturating_add(delta);

				if let Some(dt) = dt.filter(|dt| *dt >= SPEL_MIN_PEAK_DT) {
					// µJ / s / 1e6 = W
					zone.peak_watts = zone
						.peak_watts
						.max(delta as f64 / dt.as_secs_f64() / 1_000_000.0);
				}
			}
			zone.last_uj = Some(uj);
		}

		self.elapsed += dt.unwrap_or_default();
		self.last_read = Some(now);

		Ok(())
	}

	fn finish(self) -> Vec<SubsystemUsage> {
		let secs = self.elapsed.as_secs_f64();
		if secs <= 0.0 {
			return Vec::new();
		}

		let usage = self.zones.into_iter().map(|zone| SubsystemUsage {
			average: zone.total_uj as f64 / secs / 1_000_000.0,
			peak: zone.peak_watts,
			depth: if OUTSIDE_SOC.contains(&zone.name.as_str()) {
				2
			} else {
				zone.depth
			},
			name: zone.name,
		});

		let (mut sys, mut siblings, mut inside_soc) = (Vec::new(), Vec::new(), Vec::new());
		for usage in usage {
			match usage.depth {
				0 | 1 => sys.push(usage),
				2 => siblings.push(usage),
				_ => inside_soc.push(usage),
			}
		}
		siblings.sort_by(|a, b| b.average.total_cmp(&a.average));
		inside_soc.sort_by(|a, b| b.average.total_cmp(&a.average));

		// sys, then each rail from most to least power with soc's own rails right below soc
		let mut out = sys;
		for sibling in siblings {
			let is_soc = sibling.name == "soc";
			out.push(sibling);
			if is_soc {
				out.append(&mut inside_soc);
			}
		}
		// no soc zone to nest them under
		out.append(&mut inside_soc);

		out
	}
}

fn spel_note(err: &anyhow::Error) -> String {
	let denied = err
		.chain()
		.filter_map(|x| x.downcast_ref::<io::Error>())
		.any(|x| x.kind() == io::ErrorKind::PermissionDenied);

	if denied {
		"SPEL energy counters are root-only, is the daemon running as root?".to_string()
	} else {
		format!("{err:#}")
	}
}

fn validate_request(duration: Duration, sample_cnt: usize) -> Result<()> {
	if sample_cnt == 0 || sample_cnt > MAX_SAMPLES {
		bail!("samples must be between 1 and {MAX_SAMPLES}, got {sample_cnt}");
	}
	if duration.is_zero() {
		bail!("interval must be at least 1 ms");
	}

	let total = duration.saturating_mul(sample_cnt as u32);
	if total > MAX_TOTAL_DURATION {
		bail!("sampling would take {total:?}, the limit is {MAX_TOTAL_DURATION:?}");
	}

	Ok(())
}

pub async fn sample_battery_usage(duration: Duration, sample_cnt: usize) -> Result<SampledBattery> {
	validate_request(duration, sample_cnt)?;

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

	let mut subsystems_note = None;
	let mut spel = match SpelSampler::start().await {
		Ok(spel) => Some(spel),
		Err(err) => {
			subsystems_note = Some(spel_note(&err));
			None
		}
	};

	// see SENSOR_SETTLE
	sleep(SENSOR_SETTLE).await;

	let mut interval = interval(duration);
	interval.set_missed_tick_behavior(MissedTickBehavior::Delay);

	let duration_hrs: f64 = duration.as_secs_f64() / (60.0 * 60.0);

	let mut samples: Vec<f64> = Vec::with_capacity(sample_cnt);
	for _ in 0..sample_cnt {
		interval.tick().await;

		// the breakdown is best effort, it must never lose the battery numbers
		if let Some(sampler) = spel.as_mut()
			&& let Err(err) = sampler.sample().await
		{
			subsystems_note = Some(spel_note(&err));
			spel = None;
		}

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

	let mut sorted = samples.clone();
	sorted.sort_by(f64::total_cmp);

	Ok(SampledBattery {
		min: sorted.first().copied().unwrap_or(0.0),
		median: sorted.get(sorted.len() / 2).copied().unwrap_or(0.0),
		max: sorted.last().copied().unwrap_or(0.0),
		remaining_watt_hours,
		average_instantaneous_usage: samples.iter().sum::<f64>() / samples.len() as f64,
		used_watt_hours: samples.iter().map(|x| x * duration_hrs).sum(),
		samples,
		subsystems: spel.map(SpelSampler::finish).unwrap_or_default(),
		subsystems_note,
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	fn usage(name: &str, depth: usize, average: f64) -> SubsystemUsage {
		SubsystemUsage {
			name: name.to_string(),
			depth,
			average,
			peak: average * 2.0,
		}
	}

	fn battery(average: f64, subsystems: Vec<SubsystemUsage>) -> SampledBattery {
		SampledBattery {
			samples: vec![average],
			average_instantaneous_usage: average,
			min: average,
			median: average,
			max: average,
			used_watt_hours: 0.0,
			remaining_watt_hours: 0.0,
			subsystems,
			subsystems_note: None,
		}
	}

	#[test]
	fn request_validation() {
		let ms = Duration::from_millis;
		assert!(validate_request(ms(100), 100).is_ok());
		assert!(validate_request(ms(1), 1).is_ok());
		assert!(validate_request(ms(100), 0).is_err());
		assert!(validate_request(ms(100), MAX_SAMPLES + 1).is_err());
		assert!(validate_request(Duration::ZERO, 100).is_err());
		// 11 minutes
		assert!(validate_request(ms(1000), 660).is_err());
		assert!(validate_request(Duration::from_millis(u64::MAX), MAX_SAMPLES).is_err());
		// usize larger than u32 must not wrap into a small value
		assert!(validate_request(ms(100), usize::MAX).is_err());
	}

	#[test]
	fn report_has_the_battery_summary() {
		let mut sampled = battery(7.5, vec![]);
		sampled.min = 5.0;
		sampled.median = 7.0;
		sampled.max = 9.0;
		sampled.used_watt_hours = 0.02;
		sampled.remaining_watt_hours = 60.0;
		sampled.samples = vec![5.0, 9.0];
		sampled.subsystems_note = Some("because".to_string());

		let report = sampled.report(false);
		assert!(
			report.contains("Average sampled battery usage: 7.50 W\n"),
			"{report}"
		);
		assert!(
			report.contains("Min / median / max: 5.00 / 7.00 / 9.00 W\n"),
			"{report}"
		);
		// 60 Wh / 7.5 W = 8 h
		assert!(report.contains("Estimated time left: 8h 00m\n"), "{report}");
		assert!(
			report.contains("Subsystem breakdown unavailable: because\n"),
			"{report}"
		);
		assert!(!report.contains("Samples:"), "{report}");
		assert!(sampled.report(true).contains("Samples: 5.00 9.00 \n"));
	}

	#[test]
	fn energy_delta_without_wrap() {
		assert_eq!(energy_delta(100, 250, 1000), 150);
		assert_eq!(energy_delta(100, 100, 1000), 0);
	}

	#[test]
	fn energy_delta_across_wrap() {
		// counter went 990 -> (wrap at 1000) -> 15
		assert_eq!(energy_delta(990, 15, 1000), 25);
	}

	fn zone(name: &str, depth: usize, total_uj: u64, peak_watts: f64) -> SpelZone {
		SpelZone {
			name: name.to_string(),
			depth,
			energy: PathBuf::new(),
			max_range_uj: 1000,
			last_uj: None,
			total_uj,
			peak_watts,
		}
	}

	#[test]
	fn finish_converts_energy_to_watts_and_orders_zones() {
		// the zones come off sysfs in path order: sys, soc, then everything else by id
		let sampler = SpelSampler {
			zones: vec![
				zone("sys", 1, 6_000_000, 6.0),
				zone("soc", 2, 2_000_000, 5.0),
				zone("cl0", 3, 500_000, 1.0),
				zone("dram", 3, 1_000_000, 2.0),
				zone("igpu", 3, 1_500_000, 0.5),
				zone("wlan", 3, 3_000_000, 3.0),
			],
			last_read: None,
			// 2 s window: 6 J / 2 s = 3 W
			elapsed: Duration::from_secs(2),
		};

		let usage = sampler.finish();
		let rows: Vec<_> = usage.iter().map(|x| (x.name.as_str(), x.depth)).collect();
		// dram and wlan are re-parented beside soc, soc's own rails follow soc by power
		assert_eq!(
			rows,
			[
				("sys", 1),
				("wlan", 2),
				("soc", 2),
				("igpu", 3),
				("cl0", 3),
				("dram", 2)
			]
		);
		assert!((usage[0].average - 3.0).abs() < 1e-9);
		assert!((usage[1].average - 1.5).abs() < 1e-9);
		assert_eq!(usage[1].peak, 3.0);
		assert!((usage[3].average - 0.75).abs() < 1e-9);
	}

	#[test]
	fn finish_without_elapsed_time_reports_nothing() {
		let sampler = SpelSampler {
			zones: vec![zone("sys", 1, 0, 0.0)],
			last_read: None,
			elapsed: Duration::ZERO,
		};
		assert!(sampler.finish().is_empty());
	}

	#[test]
	fn report_nests_subsystems_and_adds_unlisted_and_other() {
		let report = battery(
			8.0,
			vec![
				usage("sys", 1, 6.0),
				usage("wlan", 2, 3.0),
				usage("soc", 2, 1.0),
				usage("igpu", 3, 0.5),
				usage("dram", 2, 0.5),
			],
		)
		.subsystem_report(false);

		let lines: Vec<_> = report.lines().collect();
		assert_eq!(lines.len(), 8, "{report}");
		assert!(lines[1].starts_with("  sys"), "{report}");
		assert!(lines[2].starts_with("    wlan"), "{report}");
		assert!(lines[3].starts_with("    soc"), "{report}");
		assert!(lines[4].starts_with("      igpu"), "{report}");
		assert!(lines[5].starts_with("    dram"), "{report}");
		// 6 W sys - (3 + 1 + 0.5) W of depth 2 rails = 1.5 W, which is 18.8% of 8 W
		assert!(
			lines[6].contains("unlisted (sys - wlan - soc - dram)"),
			"{report}"
		);
		assert!(lines[6].contains("1.50 W"), "{report}");
		assert!(lines[6].contains("18.8%"), "{report}");
		// 8 W battery - 6 W sys = 2 W, which is 25% of the battery
		assert!(lines[7].contains("other (battery - sys)"), "{report}");
		assert!(lines[7].contains("2.00 W"), "{report}");
		assert!(lines[7].contains("25.0%"), "{report}");
		assert!(!report.contains("peak"), "{report}");
	}

	#[test]
	fn report_shows_peak_when_verbose() {
		let report = battery(8.0, vec![usage("sys", 1, 5.0)]).subsystem_report(true);
		assert!(report.contains("peak  10.00 W"), "{report}");
	}

	#[test]
	fn report_without_sys_has_no_other_row() {
		let report = battery(8.0, vec![usage("soc", 2, 4.0)]).subsystem_report(false);
		assert!(!report.contains("other"), "{report}");
	}
}
