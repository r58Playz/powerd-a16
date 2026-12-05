use std::{
	error::Error,
	future::{Future, ready},
	path::{Path, PathBuf},
	str::FromStr,
};

use anyhow::{Context, Result};
use tokio::fs;

pub async fn sysfs_exists(path: &Path) -> Result<bool> {
	fs::try_exists(Path::new("/sys/").join(path))
		.await
		.context("failed to check if sysfs path exists")
}

pub async fn sysfs_filter<F: Future<Output = bool>>(
	path: &Path,
	directory: bool,
	matches: impl Fn(&Path, &str) -> F,
) -> Result<Vec<PathBuf>> {
	let mut list = fs::read_dir(Path::new("/sys/").join(path))
		.await
		.context("failed to read dir")?;
	let mut out = Vec::new();

	while let Some(entry) = list
		.next_entry()
		.await
		.context("failed to read next entry")?
	{
		let path = entry.path();
		let entry = fs::metadata(&path)
			.await
			.context("failed to get real metadata")?;

		let ty = entry.file_type();
		if (directory && !ty.is_dir()) || (!directory && !ty.is_file()) {
			continue;
		}

		let Some(name) = path.file_name().and_then(|x| x.to_str()) else {
			continue;
		};

		if matches(&path, name).await {
			out.push(path);
		}
	}

	out.sort();

	Ok(out)
}

pub async fn sysfs_list(
	path: &Path,
	directory: bool,
	matches: impl Fn(&str) -> bool,
) -> Result<Vec<String>> {
	let entries = sysfs_filter(path, directory, |_, name| ready(matches(name))).await?;
	Ok(entries
		.into_iter()
		.filter_map(|x| {
			x.file_name()
				.and_then(|x| x.to_str())
				.map(|x| x.to_string())
		})
		.collect())
}

pub async fn sysfs_read<T>(path: &Path) -> Result<T>
where
	T: FromStr,
	<T as FromStr>::Err: Error + Sync + Send + 'static,
{
	let value = fs::read_to_string(Path::new("/sys/").join(path))
		.await
		.with_context(|| format!("failed to read sysfs {}", path.to_str().unwrap_or_default()))?;
	Ok(value.trim().parse()?)
}

pub async fn sysfs_write(path: &Path, val: impl ToString) -> Result<()> {
	let string = val.to_string();
	fs::write(Path::new("/sys/").join(path), string.as_bytes())
		.await
		.with_context(|| {
			format!(
				"failed to write sysfs value {string:?} to {}",
				path.to_str().unwrap_or_default()
			)
		})
}
