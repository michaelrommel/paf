use std::process::{Command, Stdio};

/// Whether a program is callable, resolved through the shell so that PATH and
/// Windows interop suffixes such as `wezterm.exe` are handled.
pub fn command_exists(name: &str) -> bool {
	Command::new("sh")
		.arg("-c")
		.arg(format!("command -v {name}"))
		.stdout(Stdio::null())
		.stderr(Stdio::null())
		.status()
		.map(|status| status.success())
		.unwrap_or(false)
}
