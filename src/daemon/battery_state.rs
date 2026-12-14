use anyhow::{Context, Result};
use futures::StreamExt;
use zbus::{Connection, fdo, proxy};

use crate::daemon::profile::{BatteryState, ProfileStateSender};

#[proxy(
	interface = "org.freedesktop.UPower",
	default_service = "org.freedesktop.UPower",
	default_path = "/org/freedesktop/UPower"
)]
trait UPower {
	#[zbus(property)]
	fn on_battery(&self) -> fdo::Result<bool>;
}

pub async fn watch_battery(tx: ProfileStateSender) -> Result<()> {
	let conn = Connection::system()
		.await
		.context("failed to connect to system bus")?;
	let proxy = UPowerProxy::builder(&conn)
		.build()
		.await
		.context("failed to build upower proxy")?;
	let mut stream = proxy.receive_on_battery_changed().await;

	while let Some(change) = stream.next().await {
		let state = match change.get().await.context("failed to get value")? {
			true => BatteryState::OnBattery,
			false => BatteryState::PluggedIn,
		};

		tx.set_battery_state(state)
			.context("failed to send battery state")?;
	}

	Ok(())
}
