//! One owner for the bottom of the terminal.
//!
//! Everything that is printed through [`writer`] goes above the live lines: the progress bars, and
//! below them a prompt. All of it is drawn with one lock and one write, so nothing overwrites
//! anything else, and nothing waits while a prompt is open.

use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, IsTerminal as _, Write};
use std::os::fd::AsFd as _;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

mod keyboard;
mod keys;
mod restore;
pub mod text;

pub use keyboard::{Keyboard, Pressed};
pub use keys::Key;

const LEFT_FOR_LOGS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
	pub cols: usize,
	pub rows: usize,
}

/// Lines that stay at the bottom of the terminal.
pub trait Live: Send + Sync {
	/// The lines and how wide each is without its styles. There may be at most `size.rows` of them,
	/// each at most `size.cols` wide.
	///
	/// It is called with the terminal locked, so it must not print, repaint or log.
	fn lines(&self, size: Size) -> Vec<Line>;
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Line {
	styled: String,
	width: usize,
}

impl Line {
	pub fn push(&mut self, text: &str) -> &mut Self {
		self.styled.push_str(text);
		self.width += text::width(text);
		self
	}

	/// `style` is the inside of an SGR sequence, such as `1;31`.
	pub fn push_styled(&mut self, style: &str, text: &str) -> &mut Self {
		let _ = write!(self.styled, "\x1b[{style}m");
		self.push(text);
		self.styled.push_str("\x1b[0m");
		self
	}

	pub fn width(&self) -> usize {
		self.width
	}

	pub fn styled(&self) -> &str {
		&self.styled
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
	Progress,
	Prompt,
}

#[derive(Default)]
struct Painter {
	stderr: Option<File>,
	keyboard: Option<File>,
	progress: Option<Arc<dyn Live>>,
	prompt: Option<Arc<dyn Live>>,
	drawn: Vec<Line>,
	unfinished: Vec<u8>,
	mid_line: bool,
}

static PAINTER: LazyLock<Mutex<Painter>> = LazyLock::new(|| {
	let stderr = io::stderr();
	let usable = stderr.is_terminal() && !dumb();
	Mutex::new(Painter {
		stderr: usable
			.then(|| stderr.as_fd().try_clone_to_owned().ok())
			.flatten()
			.map(File::from),
		..Painter::default()
	})
});

fn dumb() -> bool {
	std::env::var_os("TERM").is_none_or(|term| term.is_empty() || term == "dumb")
}

fn painter() -> MutexGuard<'static, Painter> {
	PAINTER.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether styles may use colors.
pub fn colors() -> bool {
	io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
}

/// Shows live lines until it is dropped.
#[must_use]
pub struct Attached(Place);

pub fn attach(place: Place, live: Arc<dyn Live>) -> Attached {
	let mut painter = painter();
	*painter.place(place) = Some(live);
	painter.paint(&[]);
	Attached(place)
}

impl Drop for Attached {
	fn drop(&mut self) {
		let mut painter = painter();
		*painter.place(self.0) = None;
		painter.paint(&[]);
	}
}

/// Draws the live lines again when they or the size of the terminal changed.
pub fn repaint() {
	painter().paint(&[]);
}

/// Stderr, above the live lines.
#[derive(Debug, Clone, Copy, Default)]
pub struct Writer;

pub fn writer() -> Writer {
	Writer
}

impl Write for Writer {
	fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
		self.write_all(buf)?;
		Ok(buf.len())
	}

	fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
		let mut painter = painter();
		if painter.stderr.is_none() {
			return io::stderr().write_all(buf);
		}
		painter.print(buf);
		Ok(())
	}

	fn flush(&mut self) -> io::Result<()> {
		Ok(())
	}
}

impl Painter {
	fn place(&mut self, place: Place) -> &mut Option<Arc<dyn Live>> {
		match place {
			Place::Progress => &mut self.progress,
			Place::Prompt => &mut self.prompt,
		}
	}

	fn print(&mut self, buf: &[u8]) {
		self.unfinished.extend_from_slice(buf);
		let whole = if self.drawn.is_empty() {
			self.unfinished.len()
		} else {
			let end = self.unfinished.iter().rposition(|b| *b == b'\n');
			end.map_or(0, |end| end + 1)
		};
		if whole == 0 {
			return;
		}
		let rest = self.unfinished.split_off(whole);
		let lines = std::mem::replace(&mut self.unfinished, rest);
		self.paint(&lines);
	}

	fn compose(&self, size: Size) -> Vec<Line> {
		let mut rows = size.rows.saturating_sub(LEFT_FOR_LOGS).max(1);
		let mut lines = |live: &Option<Arc<dyn Live>>| {
			let mut lines = match live {
				Some(live) if rows > 0 => live.lines(Size { rows, ..size }),
				_ => Vec::new(),
			};
			lines.truncate(rows);
			rows -= lines.len();
			lines
		};
		let prompt = lines(&self.prompt);
		let mut out = if self.stderr.is_some() {
			lines(&self.progress)
		} else {
			Vec::new()
		};
		out.extend(prompt);
		out
	}

	fn paint(&mut self, above: &[u8]) {
		let Some(terminal) = self.stderr.as_ref().or(self.keyboard.as_ref()) else {
			return;
		};
		if self.keyboard.is_some() && !restore::pending() {
			let mut terminal = terminal;
			let _ = terminal.write_all(above);
			return;
		}
		let size = keyboard::size(terminal);
		let mut lines = self.compose(size);
		if above.is_empty() && lines == self.drawn {
			return;
		}

		let mut out = b"\x1b[?2026h".to_vec();
		out.extend(erase(&self.drawn, size.cols));
		out.extend_from_slice(above);
		if let Some(last) = above.last() {
			self.mid_line = *last != b'\n';
		}
		if self.mid_line && !lines.is_empty() {
			out.extend_from_slice(b"\r\n");
			self.mid_line = false;
		}
		for (index, line) in lines.iter().enumerate() {
			if index > 0 {
				out.extend_from_slice(b"\r\n");
			}
			out.extend_from_slice(line.styled.as_bytes());
		}
		out.extend_from_slice(b"\x1b[?2026l");
		std::mem::swap(&mut self.drawn, &mut lines);
		if self.drawn.is_empty() && !self.unfinished.is_empty() {
			out.append(&mut self.unfinished);
			self.mid_line = true;
		}

		let mut terminal = terminal;
		let _ = terminal.write_all(&out);
		if self.keyboard.is_some() {
			restore::erase_with(erase(&self.drawn, size.cols));
		}
	}
}

/// A terminal that got narrower has wrapped the lines that were drawn.
pub(crate) fn erase(drawn: &[Line], cols: usize) -> Vec<u8> {
	let rows: usize = drawn
		.iter()
		.map(|line| line.width.div_ceil(cols.max(1)).max(1))
		.sum();
	match rows {
		0 => Vec::new(),
		1 => b"\r\x1b[J".to_vec(),
		rows => format!("\r\x1b[{}A\x1b[J", rows - 1).into_bytes(),
	}
}

#[cfg(test)]
mod tests {
	use std::io::Read as _;
	use std::sync::Arc;

	use super::{Line, Live, Painter, Size, erase};

	struct Rows(usize);

	impl Live for Rows {
		fn lines(&self, size: Size) -> Vec<Line> {
			(0..self.0.min(size.rows))
				.map(|row| {
					let mut line = Line::default();
					line.push_styled("1", &format!("r{row}"));
					line
				})
				.collect()
		}
	}

	#[test]
	fn a_prompt_gets_its_rows_before_the_progress() {
		let painter = Painter {
			stderr: Some(std::fs::File::open("/dev/null").expect("null")),
			progress: Some(Arc::new(Rows(30))),
			prompt: Some(Arc::new(Rows(12))),
			..Painter::default()
		};
		let count = |rows| painter.compose(Size { cols: 80, rows }).len();
		assert_eq!(count(24), 21);
		assert_eq!(count(60), 42);
		assert_eq!(count(5), 2);
	}

	#[test]
	fn lines_go_above_and_unfinished_ones_wait() {
		let (mut shown, terminal) = std::os::unix::net::UnixStream::pair().expect("pair");
		let mut painter = Painter {
			stderr: Some(std::fs::File::from(std::os::fd::OwnedFd::from(terminal))),
			progress: Some(Arc::new(Rows(2))),
			..Painter::default()
		};
		painter.print(b"one\n");
		painter.print(b"tw");
		painter.print(b"o\nthr");
		painter.progress = None;
		painter.paint(&[]);
		drop(painter);
		let mut out = String::new();
		shown.read_to_string(&mut out).expect("read");
		let out = out.replace("\x1b[?2026h", "").replace("\x1b[?2026l", "");
		let bars = "\x1b[1mr0\x1b[0m\r\n\x1b[1mr1\x1b[0m";
		let clear = "\r\x1b[1A\x1b[J";
		assert_eq!(out, format!("one\n{bars}{clear}two\n{bars}{clear}thr"));
	}

	#[test]
	fn erases_what_a_narrower_terminal_wrapped() {
		let mut line = Line::default();
		line.push(&"x".repeat(100));
		assert_eq!(erase(&[line.clone()], 100), b"\r\x1b[J");
		assert_eq!(erase(&[line.clone(), line], 60), b"\r\x1b[3A\x1b[J");
	}
}
