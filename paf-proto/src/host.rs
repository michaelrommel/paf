//! Which machine a report comes from.
//!
//! With the daemon reachable over an ssh reverse tunnel, several tmux servers can
//! report into the same sidebar, and tmux pane ids are only unique per server. The
//! host name qualifies them.
//!
//! The daemon's own machine is represented by the empty string on the wire, so that
//! a client predating remote support keeps working and a purely local setup carries
//! no host at all. `local()` returns the real name; the daemon normalises its own
//! name to empty when it stores things.

use std::sync::OnceLock;

/// Hostname of this machine, or `PAF_HOST` when set.
///
/// Resolved once. `PAF_HOST` exists because a hostname is not always the name you
/// ssh to, and because containers tend to invent unhelpful ones.
pub fn local() -> &'static str {
	static HOST: OnceLock<String> = OnceLock::new();
	HOST.get_or_init(resolve)
}

fn resolve() -> String {
	if let Ok(name) = std::env::var("PAF_HOST")
		&& !name.trim().is_empty()
	{
		return name.trim().to_string();
	}
	// Linux exposes this without a libc call, which keeps the dependency list flat.
	if let Ok(name) = std::fs::read_to_string("/proc/sys/kernel/hostname")
		&& !name.trim().is_empty()
	{
		return short(name.trim());
	}
	// macOS and the BSDs have no /proc, and HOSTNAME is a shell variable that a
	// daemon started by WezTerm or tmux never inherits. Asking the system once is
	// still cheaper than a libc dependency, and the answer is cached for the process.
	if let Some(name) = hostname_command()
		&& !name.trim().is_empty()
	{
		return short(name.trim());
	}
	if let Ok(name) = std::env::var("HOSTNAME")
		&& !name.trim().is_empty()
	{
		return short(name.trim());
	}
	"localhost".to_string()
}

/// `hostname(1)` exists on macOS, the BSDs and every Linux distribution worth the
/// name. A failure here is not worth reporting: the caller falls through.
fn hostname_command() -> Option<String> {
	let out = std::process::Command::new("hostname").output().ok()?;
	if !out.status.success() {
		return None;
	}
	String::from_utf8(out.stdout).ok()
}

/// Sidebar rows are 35 columns wide, so a fully qualified name is not useful.
fn short(name: &str) -> String {
	name.split('.').next().unwrap_or(name).to_string()
}
