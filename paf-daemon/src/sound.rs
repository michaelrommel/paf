use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Several agents can settle at once. Collapse those into a single chime.
static LAST_PLAYED: Mutex<Option<Instant>> = Mutex::new(None);
const DEBOUNCE: Duration = Duration::from_millis(1500);

/// Play the completion chime. Cheap no-op when sound is off or nothing can play it.
pub fn play_done() {
	if std::env::var("PAF_SOUND").is_ok_and(|v| v == "off" || v == "0") {
		return;
	}

	{
		let mut last = LAST_PLAYED.lock().unwrap();
		let now = Instant::now();
		if last.is_some_and(|t| now.duration_since(t) < DEBOUNCE) {
			return;
		}
		*last = Some(now);
	}

	let Some(path) = sound_path() else {
		tracing::warn!("done sound not found");
		return;
	};
	let Some((program, mut args)) = player() else {
		tracing::warn!("no audio player found");
		return;
	};
	args.push(path.to_string_lossy().into_owned());

	let result = Command::new(&program)
		.args(&args)
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::null())
		.spawn();

	match result {
		// Reap the child so it does not linger as a zombie.
		Ok(mut child) => {
			std::thread::spawn(move || {
				let _ = child.wait();
			});
		}
		Err(err) => tracing::warn!(%err, %program, "playing done sound failed"),
	}
}

fn sound_path() -> Option<PathBuf> {
	if let Ok(path) = std::env::var("PAF_SOUND_DONE")
		&& !path.is_empty()
	{
		return Some(PathBuf::from(path));
	}

	let mut candidates = Vec::new();
	if let Ok(dir) = std::env::var("PAF_SOUNDS_DIR")
		&& !dir.is_empty()
	{
		candidates.push(PathBuf::from(dir));
	}
	// Next to the installed binary, then the source checkout for development.
	if let Ok(exe) = std::env::current_exe()
		&& let Some(dir) = exe.parent()
	{
		candidates.push(dir.join("assets"));
		candidates.push(dir.join("../assets"));
	}
	candidates.push(PathBuf::from(concat!(
		env!("CARGO_MANIFEST_DIR"),
		"/../assets"
	)));

	candidates
		.into_iter()
		.flat_map(|dir| [dir.join("done.wav"), dir.join("done.flac")])
		.find(|p| p.is_file())
}

/// Pick an audio player. `PAF_SOUND_CMD` overrides and receives the file as last argument.
fn player() -> Option<(String, Vec<String>)> {
	if let Ok(cmd) = std::env::var("PAF_SOUND_CMD")
		&& !cmd.trim().is_empty()
	{
		let mut parts = cmd.split_whitespace().map(str::to_owned);
		let program = parts.next()?;
		return Some((program, parts.collect()));
	}

	const CANDIDATES: &[(&str, &[&str])] = &[
		("paplay", &[]),
		("pw-play", &[]),
		("aplay", &["-q"]),
		("play", &["-q"]),
		("ffplay", &["-nodisp", "-autoexit", "-loglevel", "quiet"]),
	];

	CANDIDATES.iter().find(|(name, _)| crate::util::command_exists(name)).map(|(name, args)| {
		(
			(*name).to_string(),
			args.iter().map(|a| (*a).to_string()).collect(),
		)
	})
}
