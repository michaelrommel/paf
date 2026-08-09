use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Which notification to play.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Chime {
	Done,
	Attention,
}

impl Chime {
	fn file(self) -> &'static str {
		match self {
			Chime::Done => "done.wav",
			Chime::Attention => "request.wav",
		}
	}

	fn env(self) -> &'static str {
		match self {
			Chime::Done => "PAF_SOUND_DONE",
			Chime::Attention => "PAF_SOUND_ATTENTION",
		}
	}
}

/// Several agents can settle at once. Collapse those into a single chime.
/// Tracked per sound, so a question right after a completion is still audible.
static LAST_DONE: Mutex<Option<Instant>> = Mutex::new(None);
static LAST_ATTENTION: Mutex<Option<Instant>> = Mutex::new(None);
const DEBOUNCE: Duration = Duration::from_millis(1500);

fn last_played(chime: Chime) -> &'static Mutex<Option<Instant>> {
	match chime {
		Chime::Done => &LAST_DONE,
		Chime::Attention => &LAST_ATTENTION,
	}
}

/// Play a notification. Cheap no-op when sound is off or nothing can play it.
pub fn play(chime: Chime) {
	if std::env::var("PAF_SOUND").is_ok_and(|v| v == "off" || v == "0") {
		return;
	}

	{
		let mut last = last_played(chime).lock().unwrap();
		let now = Instant::now();
		if last.is_some_and(|t| now.duration_since(t) < DEBOUNCE) {
			return;
		}
		*last = Some(now);
	}

	let Some(path) = sound_path(chime) else {
		tracing::warn!(file = chime.file(), "sound not found");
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
		Err(err) => tracing::warn!(%err, %program, "playing sound failed"),
	}
}

fn sound_path(chime: Chime) -> Option<PathBuf> {
	if let Ok(path) = std::env::var(chime.env())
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
		.map(|dir| dir.join(chime.file()))
		.find(|path| path.is_file())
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

	CANDIDATES
		.iter()
		.find(|(name, _)| crate::util::command_exists(name))
		.map(|(name, args)| {
			(
				(*name).to_string(),
				args.iter().map(|a| (*a).to_string()).collect(),
			)
		})
}
