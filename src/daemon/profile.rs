use std::{
	collections::{HashMap, hash_map},
	path::PathBuf,
};

use anyhow::{Context, Result};
use log::warn;
use serde::{Deserialize, Serialize};
use tokio::{
	fs,
	sync::{mpsc, oneshot, watch},
	task::JoinHandle,
};

use crate::daemon::{
	ppd::PpdProfile,
	sensors::{A16FanControl, Sensors, SensorsInfo},
};

#[derive(Serialize, Deserialize)]
pub struct Profile {
	pub name: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub ppd_name: Option<PpdProfile>,

	pub sensors: Sensors,

	/// What "performance level" this profile is. When multiple profiles are held, the highest
	/// priority (so highest performance) one will be applied.
	pub priority: usize,
}

#[derive(Deserialize)]
pub struct PpdConfig {
	pub powersave: String,
	pub balanced: String,
	pub performance: String,
}
#[derive(Deserialize)]
pub struct DefaultsConfig {
	pub on_battery: ProfileRef,
	pub on_ac: ProfileRef,
}

#[derive(Clone, Copy, Debug)]
pub enum BatteryState {
	PluggedIn,
	OnBattery,
}

#[derive(Clone, Debug)]
pub enum ProfileRef {
	Name(String),
	Ppd(PpdProfile),
}
impl<'de> Deserialize<'de> for ProfileRef {
	fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
	where
		D: serde::Deserializer<'de>,
	{
		Ok(Self::Name(String::deserialize(deserializer)?))
	}
}

enum ProfileThreadCommand {
	ProfileDirChanged(oneshot::Sender<Result<()>>),
	BatteryStateChanged(BatteryState),
	GetState(oneshot::Sender<ProfileTaskState>),
	TakePpdState(oneshot::Sender<PpdState>),
	CreateHold(ProfileRef, oneshot::Sender<Result<usize>>),
	RemoveHolds(Vec<usize>, oneshot::Sender<Result<()>>),
	SetManualProfile(Option<ProfileRef>, oneshot::Sender<Result<()>>),
}

pub struct ProfileTaskState {
	pub active_ppd: Option<PpdProfile>,
	pub holds: Vec<Hold>,
	pub manual: Option<ProfileRef>,
	pub battery_state: BatteryState,
	pub battery_state_profile: ProfileRef,
}

pub(super) struct PpdState {
	pub active_profile: PpdProfile,
	pub profile_changes: Vec<PpdProfile>,
	pub hold_ids: Vec<usize>,
}

#[derive(Clone)]
pub struct Hold {
	pub id: usize,
	pub profile: ProfileRef,
	/// priority of self.profile
	priority: usize,
}

pub struct ProfileState {
	profile_dir: PathBuf,
	ppd_config: PpdConfig,
	defaults_config: DefaultsConfig,

	profiles: HashMap<String, Profile>,

	holds: Vec<Hold>,
	next_hold_id: usize,

	manual: Option<ProfileRef>,
	battery_state: BatteryState,
	active_ppd: Option<PpdProfile>,
	ppd_changes: Vec<PpdProfile>,
	fans: A16FanControl,

	rx: mpsc::UnboundedReceiver<ProfileThreadCommand>,
	tx: watch::Sender<()>,
}
impl ProfileState {
	pub async fn start(
		profile_dir: PathBuf,
		ppd_config: PpdConfig,
		defaults_config: DefaultsConfig,
	) -> Result<(
		JoinHandle<Result<()>>,
		ProfileStateSender,
		ProfileStateReceiver,
	)> {
		let (mpsc_tx, rx) = mpsc::unbounded_channel();
		let (tx, watch_rx) = watch::channel(());

		let mut task = Self {
			profile_dir,
			ppd_config,
			defaults_config,

			profiles: HashMap::new(),

			holds: Vec::new(),
			next_hold_id: 0,

			manual: None,
			battery_state: BatteryState::PluggedIn,
			active_ppd: None,
			ppd_changes: Vec::new(),
			fans: A16FanControl::start(),

			rx,
			tx,
		};

		let profiles = task
			.scan_profile_dir()
			.await
			.context("failed to scan profile dir")?;
		task.update_profiles(profiles);

		let ret = tokio::spawn(task.run());

		Ok((
			ret,
			ProfileStateSender { tx: mpsc_tx },
			ProfileStateReceiver { rx: watch_rx },
		))
	}

	fn battery_state_profile(&self, state: BatteryState) -> &ProfileRef {
		match state {
			BatteryState::OnBattery => &self.defaults_config.on_battery,
			BatteryState::PluggedIn => &self.defaults_config.on_ac,
		}
	}

	fn get_profile(&self, profile: &ProfileRef) -> Result<&Profile> {
		let name = match profile {
			ProfileRef::Name(x) => x,
			ProfileRef::Ppd(x) => match x {
				PpdProfile::PowerSaver => &self.ppd_config.powersave,
				PpdProfile::Balanced => &self.ppd_config.balanced,
				PpdProfile::Performance => &self.ppd_config.performance,
			},
		};

		self.profiles
			.get(name)
			.with_context(|| format!("no profile found for name {name:?} ({profile:?})"))
	}

	fn effective_profile(&self) -> &ProfileRef {
		self.holds
			.iter()
			.max_by_key(|x| x.priority)
			.map(|x| &x.profile)
			.or(self.manual.as_ref())
			.unwrap_or(self.battery_state_profile(self.battery_state))
	}

	fn ppd_name(&self, reference: &ProfileRef, profile: &Profile) -> Option<PpdProfile> {
		match reference {
			ProfileRef::Ppd(ppd) => Some(*ppd),
			ProfileRef::Name(name) => profile.ppd_name.or_else(|| {
				let config = &self.ppd_config;
				[
					(&config.balanced, PpdProfile::Balanced),
					(&config.powersave, PpdProfile::PowerSaver),
					(&config.performance, PpdProfile::Performance),
				]
				.into_iter()
				.find_map(|(configured, ppd)| (configured == name).then_some(ppd))
			}),
		}
	}

	async fn apply_profile(&self, reference: &ProfileRef) -> Result<Option<PpdProfile>> {
		let profile = self
			.get_profile(reference)
			.context("failed to get effective profile")?;

		let mut info = SensorsInfo::read()
			.await
			.context("failed to read current state")?;
		profile
			.sensors
			.apply(&mut info)
			.context("failed to apply profile")?;
		info.write().await.context("failed to write profile")?;
		self.fans
			.apply(profile.sensors.a16_fans.as_ref())
			.await
			.context("failed to apply fan config")?;

		Ok(self.ppd_name(reference, profile))
	}

	fn active_ppd_profile(&self) -> PpdProfile {
		self.active_ppd.unwrap_or(PpdProfile::Balanced)
	}

	fn set_active_ppd(&mut self, profile: Option<PpdProfile>) {
		let previous = self.active_ppd_profile();
		self.active_ppd = profile;
		let active = self.active_ppd_profile();
		// The watch channel can coalesce wake-ups, so retain each transition for PPD.
		if active != previous {
			self.ppd_changes.push(active);
		}
	}

	async fn apply_effective_profile(&mut self) -> Result<()> {
		let profile = self.apply_profile(self.effective_profile()).await?;
		self.set_active_ppd(profile);
		Ok(())
	}

	async fn try_apply_effective_profile(&mut self) {
		if let Err(err) = self.apply_effective_profile().await {
			warn!("failed to apply effective profile: {err:?}");
		}
	}

	async fn scan_profile_dir(&mut self) -> Result<HashMap<String, Profile>> {
		let mut profiles = HashMap::new();

		let mut reader = fs::read_dir(&self.profile_dir)
			.await
			.context("failed to read profile dir")?;

		while let Some(entry) = reader
			.next_entry()
			.await
			.context("failed to read profile dir")?
		{
			if !entry
				.file_type()
				.await
				.context("failed to read file_type")?
				.is_file()
			{
				continue;
			}
			if entry
				.path()
				.file_name()
				.and_then(|x| x.to_str())
				.is_none_or(|x| !x.ends_with(".profile.json"))
			{
				continue;
			}

			let profile: Profile = serde_json::from_str(
				&fs::read_to_string(entry.path())
					.await
					.context("failed to read file")?,
			)
			.context("failed to parse profile")?;

			if let hash_map::Entry::Vacant(profile_entry) = profiles.entry(profile.name.clone()) {
				profile_entry.insert(profile);
			} else {
				warn!(
					"profile {:?} name conflicts with another already loaded profile",
					entry.file_name()
				);
			}
		}

		Ok(profiles)
	}

	fn update_profiles(&mut self, profiles: HashMap<String, Profile>) {
		self.profiles = profiles;

		let mut holds = std::mem::take(&mut self.holds);
		holds.retain_mut(|hold| {
			let Ok(profile) = self.get_profile(&hold.profile) else {
				return false;
			};
			hold.priority = profile.priority;
			true
		});
		self.holds = holds;

		if self
			.manual
			.as_ref()
			.is_some_and(|x| self.get_profile(x).is_err())
		{
			self.manual = None;
		}
	}

	async fn run(mut self) -> Result<()> {
		self.try_apply_effective_profile().await;
		self.tx.send_replace(());

		while let Some(ev) = self.rx.recv().await {
			match ev {
				ProfileThreadCommand::ProfileDirChanged(tx) => {
					let ret = try {
						let new_profiles = self.scan_profile_dir().await?;
						self.update_profiles(new_profiles);
						self.apply_effective_profile().await?;
						self.tx.send_replace(());
					};
					let _ = tx.send(ret);
				}
				ProfileThreadCommand::BatteryStateChanged(state) => {
					self.battery_state = state;
					self.try_apply_effective_profile().await;
					self.tx.send_replace(());
				}
				ProfileThreadCommand::GetState(tx) => {
					let _ = tx.send(ProfileTaskState {
						active_ppd: self.active_ppd,
						holds: self.holds.clone(),
						manual: self.manual.clone(),
						battery_state: self.battery_state,
						battery_state_profile: self
							.battery_state_profile(self.battery_state)
							.clone(),
					});
				}
				ProfileThreadCommand::TakePpdState(tx) => {
					let state = PpdState {
						active_profile: self.active_ppd_profile(),
						profile_changes: std::mem::take(&mut self.ppd_changes),
						hold_ids: self.holds.iter().map(|hold| hold.id).collect(),
					};
					if let Err(state) = tx.send(state) {
						self.ppd_changes = state.profile_changes;
					}
				}
				ProfileThreadCommand::CreateHold(profile, tx) => {
					let ret = try {
						let priority = self
							.get_profile(&profile)
							.context("failed to get profile")?
							.priority;

						let id = self.next_hold_id;
						self.next_hold_id = id.checked_add(1).context("hold IDs exhausted")?;

						self.holds.push(Hold {
							id,
							profile,
							priority,
						});
						if let Err(err) = self.apply_effective_profile().await {
							self.holds.pop();
							self.try_apply_effective_profile().await;
							Err(err).context("failed to apply profile")?;
						}

						id
					};
					if let Err(Ok(_)) = tx.send(ret) {
						self.holds.pop();
						self.try_apply_effective_profile().await;
					}
					self.tx.send_replace(());
				}
				ProfileThreadCommand::RemoveHolds(ids, tx) => {
					let old_len = self.holds.len();
					self.holds.retain(|hold| !ids.contains(&hold.id));
					let ret = if self.holds.len() == old_len {
						Ok(())
					} else {
						let ret = self
							.apply_effective_profile()
							.await
							.context("failed to apply profile");
						self.tx.send_replace(());
						ret
					};
					let _ = tx.send(ret);
				}
				ProfileThreadCommand::SetManualProfile(profile, tx) => {
					let target = profile
						.as_ref()
						.unwrap_or(self.battery_state_profile(self.battery_state));
					let ret = match self.apply_profile(target).await {
						Ok(ppd) => {
							self.holds.clear();
							self.manual = profile;
							self.set_active_ppd(ppd);
							self.tx.send_replace(());
							Ok(())
						}
						Err(err) => {
							self.try_apply_effective_profile().await;
							self.tx.send_replace(());
							Err(err).context("failed to apply profile")
						}
					};
					let _ = tx.send(ret);
				}
			}
		}

		Ok(())
	}
}

pub struct ProfileStateReceiver {
	rx: watch::Receiver<()>,
}
impl ProfileStateReceiver {
	pub async fn changed(&mut self) -> bool {
		self.rx.changed().await.is_ok()
	}
}
impl Clone for ProfileStateReceiver {
	fn clone(&self) -> Self {
		Self {
			rx: self.rx.clone(),
		}
	}
}

pub struct ProfileStateSender {
	tx: mpsc::UnboundedSender<ProfileThreadCommand>,
}
impl ProfileStateSender {
	pub async fn get_state(&self) -> Result<ProfileTaskState> {
		let (tx, rx) = oneshot::channel();
		self.tx
			.send(ProfileThreadCommand::GetState(tx))
			.context("failed to contact task")?;
		rx.await.context("failed to contact task")
	}
	pub(super) async fn take_ppd_state(&self) -> Result<PpdState> {
		let (tx, rx) = oneshot::channel();
		self.tx
			.send(ProfileThreadCommand::TakePpdState(tx))
			.context("failed to contact task")?;
		rx.await.context("failed to contact task")
	}
	pub fn set_battery_state(&self, battery_state: BatteryState) -> Result<()> {
		self.tx
			.send(ProfileThreadCommand::BatteryStateChanged(battery_state))
			.context("failed to contact task")
	}

	pub async fn notify_profile_dir_changed(&self) -> Result<()> {
		let (tx, rx) = oneshot::channel();
		self.tx
			.send(ProfileThreadCommand::ProfileDirChanged(tx))
			.context("failed to contact task")?;
		rx.await.context("failed to contact task")?
	}

	pub async fn create_hold(&self, profile: ProfileRef) -> Result<usize> {
		let (tx, rx) = oneshot::channel();
		self.tx
			.send(ProfileThreadCommand::CreateHold(profile, tx))
			.context("failed to contact task")?;

		rx.await.context("failed to contact task")?
	}

	pub async fn remove_holds(&self, ids: Vec<usize>) -> Result<()> {
		let (tx, rx) = oneshot::channel();
		self.tx
			.send(ProfileThreadCommand::RemoveHolds(ids, tx))
			.context("failed to contact task")?;

		rx.await.context("failed to contact task")?
	}

	pub async fn set_manual_profile(&self, profile: Option<ProfileRef>) -> Result<()> {
		let (tx, rx) = oneshot::channel();
		self.tx
			.send(ProfileThreadCommand::SetManualProfile(profile, tx))
			.context("failed to contact task")?;

		rx.await.context("failed to contact task")?
	}
}
impl Clone for ProfileStateSender {
	fn clone(&self) -> Self {
		Self {
			tx: self.tx.clone(),
		}
	}
}
