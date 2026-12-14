use std::{
	io::{self, Read, Write},
	net::Shutdown,
	os::{
		linux::net::SocketAddrExt,
		unix::net::{SocketAddr, UnixStream},
	},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize)]
pub enum DaemonMessage {
	Info,
	Apply {
		name: String,
	},
	Restore,
	Reload,
	SampleBattery {
		samples: usize,
		interval_ms: u64,
		verbose: bool,
	},
}

pub fn socket_addr() -> io::Result<SocketAddr> {
	SocketAddr::from_abstract_name(b"powerd")
}

pub fn send_message(message: DaemonMessage) -> Result<()> {
	let mut stream =
		UnixStream::connect_addr(&socket_addr()?).context("failed to connect to daemon socket")?;
	serde_json::to_writer(&mut stream, &message).context("failed to send daemon message")?;
	stream
		.shutdown(Shutdown::Write)
		.context("failed to shut down daemon socket write side")?;

	let mut stdout = io::stdout().lock();
	let mut buffer = [0; 8192];
	loop {
		let len = match stream.read(&mut buffer) {
			Ok(0) => return Ok(()),
			Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
			result => result.context("failed to read daemon response")?,
		};
		stdout
			.write_all(&buffer[..len])
			.context("failed to write daemon response to stdout")?;
		stdout.flush().context("failed to flush stdout")?;
	}
}
