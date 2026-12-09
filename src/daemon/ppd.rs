use std::{collections::HashMap, str::FromStr};

use anyhow::{Context, Result};
use futures::StreamExt;
use log::{info, warn};
use serde::{Deserialize, Serialize};
use zbus::{
	Connection, Variant,
	fdo::{self, DBusProxy},
	message::Header,
	names::{BusName, OwnedUniqueName, UniqueName},
	object_server::SignalEmitter,
};

use crate::daemon::profile::{ProfileRef, ProfileStateReceiver, ProfileStateSender};

const NAME: &str = "org.freedesktop.UPower.PowerProfiles";
const PATH: &str = "/org/freedesktop/UPower/PowerProfiles";
const VERSION: &str = "0.30.0";

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum PpdProfile {
	PowerSaver,
	Balanced,
	Performance,
}

impl PpdProfile {
	const ALL: [Self; 3] = [Self::PowerSaver, Self::Balanced, Self::Performance];

	fn as_str(self) -> &'static str {
		match self {
			Self::PowerSaver => "power-saver",
			Self::Balanced => "balanced",
			Self::Performance => "performance",
		}
	}
}

impl FromStr for PpdProfile {
	type Err = fdo::Error;

	fn from_str(value: &str) -> fdo::Result<Self> {
		Self::ALL
			.into_iter()
			.find(|profile| profile.as_str() == value)
			.ok_or_else(|| fdo::Error::InvalidArgs(format!("invalid power profile {value:?}")))
	}
}

struct ProfileHold {
	id: usize,
	cookie: u32,
	profile: PpdProfile,
	reason: String,
	application_id: String,
	sender: OwnedUniqueName,
}

struct PowerProfiles {
	profile_tx: ProfileStateSender,
	active_profile: PpdProfile,
	holds: Vec<ProfileHold>,
	published_cookies: Vec<u32>,
}

#[zbus::interface(name = "org.freedesktop.UPower.PowerProfiles")]
impl PowerProfiles {
	#[zbus(out_args("cookie"))]
	async fn hold_profile(
		&mut self,
		profile: &str,
		reason: String,
		application_id: String,
		#[zbus(header)] header: Header<'_>,
		#[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
	) -> fdo::Result<u32> {
		let profile = PpdProfile::from_str(profile)?;
		if profile == PpdProfile::Balanced {
			return Err(fdo::Error::Failed("balanced cannot be held".into()));
		}

		let sender = header
			.sender()
			.context("D-Bus message has no sender")
			.map_err(failed)?;
		// The disconnect handler may have run before this method acquired the interface lock.
		let bus = DBusProxy::new(emitter.connection()).await?;
		if !bus.name_has_owner(BusName::Unique(sender.clone())).await? {
			return Err(fdo::Error::Failed("profile holder disconnected".into()));
		}
		let id = self
			.profile_tx
			.create_hold(ProfileRef::Ppd(profile))
			.await
			.map_err(failed)?;
		let Ok(cookie) = u32::try_from(id) else {
			self.remove_holds(vec![id], &emitter)
				.await
				.map_err(failed)?;
			return Err(fdo::Error::Failed("profile cookies exhausted".into()));
		};

		info!(
			"application {application_id:?} held profile {} for reason {reason:?}",
			profile.as_str()
		);
		self.holds.push(ProfileHold {
			id,
			cookie,
			profile,
			reason,
			application_id,
			sender: sender.to_owned().into(),
		});
		self.refresh(&emitter, false).await;

		Ok(cookie)
	}

	async fn release_profile(
		&mut self,
		cookie: u32,
		#[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
	) -> fdo::Result<()> {
		let ids = self
			.holds
			.extract_if(.., |hold| hold.cookie == cookie)
			.map(|hold| hold.id)
			.collect();
		self.remove_holds(ids, &emitter).await.map_err(failed)
	}

	#[zbus(signal)]
	async fn profile_released(emitter: &SignalEmitter<'_>, cookie: u32) -> zbus::Result<()>;

	#[zbus(property)]
	fn active_profile(&self) -> &str {
		self.active_profile.as_str()
	}

	#[zbus(property)]
	async fn set_active_profile(
		&mut self,
		profile: &str,
		#[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
	) -> fdo::Result<()> {
		let profile = PpdProfile::from_str(profile)?;
		self.profile_tx
			.set_manual_profile(Some(ProfileRef::Ppd(profile)))
			.await
			.map_err(failed)?;
		self.refresh(&emitter, true).await;
		Ok(())
	}

	#[zbus(property)]
	fn active_profile_holds(&self) -> Vec<HashMap<&str, Variant<'_>>> {
		self.holds
			.iter()
			.map(|hold| {
				HashMap::from([
					("ApplicationId", Variant::from(hold.application_id.as_str())),
					("Profile", Variant::from(hold.profile.as_str())),
					("Reason", Variant::from(hold.reason.as_str())),
				])
			})
			.collect()
	}

	#[zbus(property(emits_changed_signal = "const"))]
	fn profiles(&self) -> Vec<HashMap<&str, Variant<'_>>> {
		PpdProfile::ALL
			.into_iter()
			.map(|profile| {
				HashMap::from([
					("Profile", Variant::from(profile.as_str())),
					("PlatformDriver", Variant::from("powerd")),
					("Driver", Variant::from("powerd")),
				])
			})
			.collect()
	}

	#[zbus(property(emits_changed_signal = "const"))]
	fn performance_inhibited(&self) -> &str {
		""
	}

	#[zbus(property(emits_changed_signal = "const"))]
	fn performance_degraded(&self) -> &str {
		""
	}

	#[zbus(property(emits_changed_signal = "const"))]
	fn actions(&self) -> Vec<&str> {
		Vec::new()
	}

	#[zbus(property(emits_changed_signal = "const"))]
	fn actions_info(&self) -> Vec<HashMap<&str, Variant<'_>>> {
		Vec::new()
	}

	fn set_action_enabled(&self, _action: &str, _enabled: bool) {}

	#[zbus(property(emits_changed_signal = "const"))]
	fn version(&self) -> &str {
		VERSION
	}

	#[zbus(property(emits_changed_signal = "false"))]
	fn battery_aware(&self) -> bool {
		true
	}

	#[zbus(property)]
	fn set_battery_aware(&mut self, _enabled: bool) {}
}

impl PowerProfiles {
	async fn refresh(&mut self, emitter: &SignalEmitter<'_>, setter_emits_active_profile: bool) {
		let mut state = match self.profile_tx.take_ppd_state().await {
			Ok(state) => state,
			Err(err) => {
				warn!("failed to read profile task state: {err:#}");
				return;
			}
		};
		for hold in self
			.holds
			.extract_if(.., |hold| !state.hold_ids.contains(&hold.id))
		{
			let destination = emitter.clone().set_destination(hold.sender.into());
			if let Err(err) = Self::profile_released(&destination, hold.cookie).await {
				warn!("failed to emit ProfileReleased: {err:#}");
			}
		}

		if setter_emits_active_profile {
			// The generated setter emits the final ActiveProfile value after this call.
			state.profile_changes.pop();
		}
		for active_profile in state.profile_changes {
			self.active_profile = active_profile;
			if let Err(err) = self.active_profile_changed(emitter).await {
				warn!("failed to emit ActiveProfile change: {err:#}");
			}
		}
		self.active_profile = state.active_profile;

		let cookies: Vec<_> = self.holds.iter().map(|hold| hold.cookie).collect();
		if self.published_cookies != cookies {
			self.published_cookies = cookies;
			if let Err(err) = self.active_profile_holds_changed(emitter).await {
				warn!("failed to emit ActiveProfileHolds change: {err:#}");
			}
		}
	}

	async fn remove_holds(&mut self, ids: Vec<usize>, emitter: &SignalEmitter<'_>) -> Result<()> {
		if ids.is_empty() {
			return Ok(());
		}
		let result = self.profile_tx.remove_holds(ids).await;
		self.refresh(emitter, false).await;
		result
	}

	async fn client_disconnected(&mut self, sender: &UniqueName<'_>, emitter: &SignalEmitter<'_>) {
		let ids = self
			.holds
			.extract_if(.., |hold| hold.sender.as_str() == sender.as_str())
			.map(|hold| hold.id)
			.collect();
		if let Err(err) = self.remove_holds(ids, emitter).await {
			warn!("failed to release holds after {sender} disconnected: {err:#}");
		}
	}
}

fn failed(err: anyhow::Error) -> fdo::Error {
	fdo::Error::Failed(format!("{err:#}"))
}

pub async fn run(
	profile_tx: ProfileStateSender,
	mut profile_rx: ProfileStateReceiver,
) -> Result<()> {
	let conn = Connection::system()
		.await
		.context("failed to connect to system bus")?;
	let bus = DBusProxy::new(&conn).await?;
	let mut disconnected = bus.receive_name_owner_changed_with_args(&[(2, "")]).await?;

	let initial = profile_tx.take_ppd_state().await?;
	conn.object_server()
		.at(
			PATH,
			PowerProfiles {
				profile_tx,
				active_profile: initial.active_profile,
				holds: Vec::new(),
				published_cookies: Vec::new(),
			},
		)
		.await?;
	let interface = conn
		.object_server()
		.interface::<_, PowerProfiles>(PATH)
		.await?;
	let emitter = interface.signal_emitter();
	conn.request_name(NAME)
		.await
		.context("failed to request PPD bus name")?;

	loop {
		tokio::select! {
			changed = profile_rx.changed() => {
				if !changed {
					return Ok(());
				}
				interface.get_mut().await.refresh(emitter, false).await;
			}
			signal = disconnected.next() => {
				let args = signal
					.as_ref()
					.context("D-Bus name owner stream closed")?
					.args()
					.context("invalid D-Bus name owner signal")?;
				if let BusName::Unique(sender) = args.name() {
					interface.get_mut().await.client_disconnected(sender, emitter).await;
				}
			}
		}
	}
}
