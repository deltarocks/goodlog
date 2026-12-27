//! Asks in the terminal, below the logs and progress bars that go through goodlog.

use std::io;
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use goodlog_terminal::{Key, Keyboard, Line, Live, Place, Pressed, Size, attach, repaint};
use tokio::sync::{Mutex as Queue, oneshot};

mod view;

const MAX_DETAILS: usize = 8;
const MAX_CHARS: usize = 2000;

/// All of it is plain text, and is shown as such.
#[derive(Debug, Clone, Default)]
pub struct Prompt {
	/// Who asks, from the machine to the program.
	pub source: Vec<String>,
	pub title: String,
	pub message: String,
	/// Labels and values.
	pub details: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Question {
	/// The first one is preselected.
	Choice(Vec<String>),
	/// Shows dots without `echo`.
	Text {
		echo: bool,
	},
	Message {
		error: bool,
	},
}

#[derive(Clone, PartialEq, Eq)]
pub enum Answer {
	Chosen(usize),
	Entered(String),
	Closed,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
	#[error("cancelled")]
	Cancelled,
	#[error("can't ask in the terminal: {0}")]
	Terminal(#[from] io::Error),
}

static QUEUE: LazyLock<Arc<Queue<()>>> = LazyLock::new(Arc::default);

/// Prompts are shown one at a time, the others wait. Dropping the future closes the prompt.
///
/// Fails at once without a terminal, or in the background of one. Ctrl+C cancels the prompt and
/// interrupts the process, as it does without a prompt.
pub async fn ask(prompt: &Prompt, question: Question) -> Result<Answer, Error> {
	let turn = QUEUE.clone().lock_owned().await;
	let form = Form::new(prompt, question);
	let (_cancel, cancelled) = UnixStream::pair()?;
	let (answer, answered) = oneshot::channel();
	std::thread::Builder::new()
		.name("goodlog-prompt".to_owned())
		.spawn(move || {
			let result = show(form, &cancelled.into());
			drop(turn);
			let _ = answer.send(result);
		})?;
	answered.await.map_err(|_| Error::Cancelled)?
}

struct Shown {
	form: Mutex<Form>,
	fits: AtomicBool,
	colors: bool,
}

impl Shown {
	fn form(&self) -> MutexGuard<'_, Form> {
		self.form.lock().unwrap_or_else(|e| e.into_inner())
	}
}

impl Live for Shown {
	fn lines(&self, size: Size) -> Vec<Line> {
		let form = self.form();
		let lines = view::render(&form, size, self.colors);
		self.fits.store(lines.is_some(), Ordering::Relaxed);
		lines.unwrap_or_else(|| view::too_small(&form, size))
	}
}

fn show(form: Form, cancelled: &OwnedFd) -> Result<Answer, Error> {
	let mut keyboard = Keyboard::open()?;
	let shown = Arc::new(Shown {
		form: Mutex::new(form),
		fits: AtomicBool::new(false),
		colors: goodlog_terminal::colors(),
	});
	let attached = attach(Place::Prompt, shown.clone());
	loop {
		let keys = match keyboard.wait(cancelled.as_fd())? {
			Pressed::Ended => return Err(Error::Cancelled),
			Pressed::Keys(keys) => keys,
		};
		for key in keys {
			if key == Key::Interrupt {
				drop(attached);
				keyboard.interrupt()?;
				return Err(Error::Cancelled);
			}
			if !shown.fits.load(Ordering::Relaxed) && key != Key::Escape {
				continue;
			}
			let pressed = shown.form().press(key);
			match pressed {
				Flow::Open => {}
				Flow::Cancelled => return Err(Error::Cancelled),
				Flow::Answered(answer) => return Ok(answer),
			}
		}
		repaint();
	}
}

enum Flow {
	Open,
	Cancelled,
	Answered(Answer),
}

struct Form {
	source: String,
	title: String,
	message: String,
	details: Vec<(String, String)>,
	question: Question,
	selected: usize,
	entered: String,
}

impl Form {
	fn new(prompt: &Prompt, question: Question) -> Self {
		let source: Vec<String> = prompt
			.source
			.iter()
			.map(|part| clean(part, false))
			.filter(|part| !part.is_empty())
			.collect();
		let mut details: Vec<(String, String)> = prompt
			.details
			.iter()
			.take(MAX_DETAILS)
			.map(|(label, value)| (clean(label, false), clean(value, false)))
			.collect();
		if prompt.details.len() > MAX_DETAILS {
			details.push((
				String::new(),
				format!("+{} more not shown", prompt.details.len() - MAX_DETAILS),
			));
		}
		let title = clean(&prompt.title, false);
		Self {
			source: source.join("  \u{203a}  "),
			title: title.strip_suffix(':').unwrap_or(&title).to_owned(),
			message: clean(&prompt.message, true),
			details,
			question: match question {
				Question::Choice(variants) => {
					Question::Choice(variants.iter().map(|v| clean(v, false)).collect())
				}
				question => question,
			},
			selected: 0,
			entered: String::new(),
		}
	}

	fn press(&mut self, key: Key) -> Flow {
		let is_text = matches!(self.question, Question::Text { .. });
		match key {
			Key::Enter => return self.accept(),
			Key::Escape => {
				return match self.question {
					Question::Message { .. } => self.accept(),
					_ => Flow::Cancelled,
				};
			}
			Key::Up | Key::Previous => self.select(-1),
			Key::Down | Key::Next => self.select(1),
			Key::Text(text) if is_text => {
				self.entered
					.push_str(text.lines().next().unwrap_or_default());
			}
			Key::Backspace => {
				self.entered.pop();
			}
			Key::Clear => self.entered.clear(),
			Key::Text(_) | Key::Interrupt => {}
		}
		Flow::Open
	}

	fn accept(&mut self) -> Flow {
		Flow::Answered(match &self.question {
			Question::Choice(variants) if variants.is_empty() => return Flow::Cancelled,
			Question::Choice(_) => Answer::Chosen(self.selected),
			Question::Text { .. } => Answer::Entered(std::mem::take(&mut self.entered)),
			Question::Message { .. } => Answer::Closed,
		})
	}

	fn select(&mut self, step: isize) {
		if let Question::Choice(variants) = &self.question
			&& !variants.is_empty()
		{
			let count = variants.len() as isize;
			self.selected = (self.selected as isize + step).rem_euclid(count) as usize;
		}
	}
}

fn changes_direction(c: char) -> bool {
	matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn clean(text: &str, keep_lines: bool) -> String {
	let mut out: String = text
		.chars()
		.take(MAX_CHARS)
		.map(|c| match c {
			'\n' | '\u{2028}' | '\u{2029}' if keep_lines => '\n',
			'\n' | '\r' | '\t' | '\u{2028}' | '\u{2029}' => ' ',
			c if c.is_control() || changes_direction(c) => char::REPLACEMENT_CHARACTER,
			c => c,
		})
		.collect();
	if text.chars().nth(MAX_CHARS).is_some() {
		out.push_str("...");
	}
	out.trim().to_owned()
}

#[cfg(test)]
mod tests {
	use goodlog_terminal::Key;

	use super::{Answer, Flow, Form, Prompt, Question, clean};

	fn choice() -> Form {
		let variants = vec!["No".to_owned(), "Yes".to_owned()];
		Form::new(&Prompt::default(), Question::Choice(variants))
	}

	#[test]
	fn the_first_variant_is_preselected_and_selection_wraps() {
		let chosen = |flow| match flow {
			Flow::Answered(Answer::Chosen(index)) => index,
			_ => panic!("not chosen"),
		};
		let mut form = choice();
		form.press(Key::Text("y".to_owned()));
		assert_eq!(chosen(form.press(Key::Enter)), 0);
		let mut form = choice();
		form.press(Key::Up);
		assert_eq!(chosen(form.press(Key::Enter)), 1);
		assert!(matches!(form.press(Key::Escape), Flow::Cancelled));
	}

	#[test]
	fn only_the_first_line_of_a_paste_is_entered() {
		let mut form = Form::new(&Prompt::default(), Question::Text { echo: false });
		form.press(Key::Text("passx".to_owned()));
		form.press(Key::Backspace);
		form.press(Key::Text("word\nsecond\n".to_owned()));
		assert!(matches!(
			form.press(Key::Enter),
			Flow::Answered(Answer::Entered(text)) if text == "password"
		));
	}

	#[test]
	fn text_cannot_reorder_or_break_its_line() {
		assert_eq!(clean("a\u{202e}b\x1bc", false), "a\u{fffd}b\u{fffd}c");
		assert_eq!(clean("host\nKey: x", false), "host Key: x");
		assert_eq!(clean("one\ntwo", true), "one\ntwo");
	}
}
