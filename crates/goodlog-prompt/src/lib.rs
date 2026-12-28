//! Asks in the terminal, below the logs and progress bars that go through goodlog.

use std::io;
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use goodlog_terminal::{
	ColorMode, Key, Keyboard, Lent, Line, Live, Place, Pressed, Size, attach, repaint,
	terminal_color_mode,
};
use tokio::sync::{Mutex as Queue, OwnedMutexGuard, oneshot};

mod view;

/// Guardrail against pathological multi-megabyte inputs; exceeded prompts are refused rather than
/// ever silently truncated.
const MAX_PROMPT_CHARS: usize = 1_000_000;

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
static WAITING: AtomicUsize = AtomicUsize::new(0);

struct Waiting;

impl Waiting {
	fn new() -> Self {
		let prev = WAITING.fetch_add(1, Ordering::Relaxed);
		if prev > 0 || QUEUE.try_lock().is_err() {
			repaint();
		}
		Self
	}
}

impl Drop for Waiting {
	fn drop(&mut self) {
		WAITING.fetch_sub(1, Ordering::Relaxed);
		repaint();
	}
}

/// Prompts are shown one at a time, the others wait. Dropping the future closes the prompt.
///
/// Fails at once without a terminal, or in the background of one. Ctrl+C cancels the prompt and
/// interrupts the process, as it does without a prompt.
pub async fn ask(prompt: &Prompt, question: Question) -> Result<Answer, Error> {
	if prompt_chars(prompt, &question) > MAX_PROMPT_CHARS {
		return Err(Error::Terminal(io::Error::new(
			io::ErrorKind::InvalidInput,
			"prompt text is too long to display safely",
		)));
	}
	let waiting = Waiting::new();
	let turn = QUEUE.clone().lock_owned().await;
	drop(waiting);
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

/// The whole terminal for another program. Prompts wait until it is dropped, and logs are held back.
pub struct Lending {
	// Dropped before `_turn` so the terminal is returned and held logs are flushed before the next
	// queued prompt opens the keyboard.
	lent: Lent,
	_turn: OwnedMutexGuard<()>,
}

impl Lending {
	/// For the stdin, stdout and stderr of the program.
	pub fn terminal(&self) -> io::Result<std::fs::File> {
		self.lent.terminal()
	}
}

/// Waits for the prompts that were asked before.
pub async fn lend() -> io::Result<Lending> {
	let waiting = Waiting::new();
	let turn = QUEUE.clone().lock_owned().await;
	drop(waiting);
	Ok(Lending {
		lent: Lent::take()?,
		_turn: turn,
	})
}

fn prompt_chars(prompt: &Prompt, question: &Question) -> usize {
	let mut total = prompt.title.chars().count() + prompt.message.chars().count();
	for part in &prompt.source {
		total = total.saturating_add(part.chars().count());
	}
	for (k, v) in &prompt.details {
		total = total
			.saturating_add(k.chars().count())
			.saturating_add(v.chars().count());
	}
	if let Question::Choice(variants) = question {
		for v in variants {
			total = total.saturating_add(v.chars().count());
		}
	}
	total
}

struct Shown {
	form: Mutex<Form>,
	fits: AtomicBool,
	mode: ColorMode,
}

impl Shown {
	fn form(&self) -> MutexGuard<'_, Form> {
		self.form.lock().unwrap_or_else(|e| e.into_inner())
	}
}

impl Live for Shown {
	fn lines(&self, size: Size) -> Vec<Line> {
		let mut form = self.form();
		form.waiting = WAITING.load(Ordering::Relaxed);
		let rendered = view::render(&mut form, size, self.mode);
		self.fits.store(rendered.is_some(), Ordering::Relaxed);
		rendered.unwrap_or_else(|| view::too_small(&form, size, self.mode))
	}
}

fn show(form: Form, cancelled: &OwnedFd) -> Result<Answer, Error> {
	let mut keyboard = Keyboard::open()?;
	let shown = Arc::new(Shown {
		form: Mutex::new(form),
		fits: AtomicBool::new(false),
		mode: terminal_color_mode(),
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
	detail_scroll: usize,
	detail_max_scroll: usize,
	detail_page: usize,
	detail_seen_bottom: bool,
	waiting: usize,
}

impl Form {
	fn new(prompt: &Prompt, question: Question) -> Self {
		let source: Vec<String> = prompt
			.source
			.iter()
			.map(|part| clean(part, false))
			.filter(|part| !part.is_empty())
			.collect();
		let details: Vec<(String, String)> = prompt
			.details
			.iter()
			.map(|(label, value)| (clean(label, false), clean(value, false)))
			.collect();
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
			detail_scroll: 0,
			detail_max_scroll: 0,
			detail_page: 1,
			detail_seen_bottom: false,
			waiting: 0,
		}
	}

	fn details_unread(&self) -> bool {
		self.detail_max_scroll > 0 && !self.detail_seen_bottom
	}

	fn sync_detail_viewport(&mut self, max_scroll: usize, page: usize) {
		if max_scroll > self.detail_max_scroll {
			self.detail_seen_bottom = false;
		}
		self.detail_max_scroll = max_scroll;
		self.detail_page = page.max(1);
		if self.detail_scroll > max_scroll {
			self.detail_scroll = max_scroll;
		}
		if max_scroll == 0 || self.detail_scroll >= max_scroll {
			self.detail_seen_bottom = true;
		}
	}

	fn scroll_details(&mut self, delta: isize) {
		if self.detail_max_scroll == 0 {
			return;
		}
		let next = (self.detail_scroll as isize + delta).clamp(0, self.detail_max_scroll as isize)
			as usize;
		self.detail_scroll = next;
	}

	fn press(&mut self, key: Key) -> Flow {
		let is_text = matches!(self.question, Question::Text { .. });
		let is_choice = matches!(self.question, Question::Choice(_));
		match key {
			Key::Enter => {
				// Never scroll or confirm on Enter while unread details have not yet been drawn.
				// Only PageDown scrolls, and `sync_detail_viewport` unlocks confirmation once the
				// end of the details has actually been rendered on screen.
				if self.details_unread() {
					return Flow::Open;
				}
				return self.accept();
			}
			Key::Escape => {
				return match self.question {
					Question::Message { .. } => self.accept(),
					_ => Flow::Cancelled,
				};
			}
			Key::PageUp => {
				let step = self.detail_page.saturating_sub(1).max(1) as isize;
				self.scroll_details(-step);
			}
			Key::PageDown => {
				let step = self.detail_page.saturating_sub(1).max(1) as isize;
				self.scroll_details(step);
			}
			Key::Up => {
				if is_choice {
					self.select(-1);
				} else {
					self.scroll_details(-1);
				}
			}
			Key::Down => {
				if is_choice {
					self.select(1);
				} else {
					self.scroll_details(1);
				}
			}
			Key::Previous => self.select(-1),
			Key::Next => self.select(1),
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
	let out: String = text
		.chars()
		.map(|c| match c {
			'\n' | '\u{2028}' | '\u{2029}' if keep_lines => '\n',
			'\n' | '\r' | '\t' | '\u{2028}' | '\u{2029}' => ' ',
			c if c.is_control() || changes_direction(c) => char::REPLACEMENT_CHARACTER,
			c => c,
		})
		.collect();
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
