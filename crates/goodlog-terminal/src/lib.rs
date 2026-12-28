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
use std::time::{Duration, Instant};

mod keyboard;
mod keys;
pub mod label;
mod lent;
mod restore;
pub mod style;
pub mod text;

pub use keyboard::{Keyboard, Pressed};
pub use keys::Key;
pub use lent::Lent;

const LEFT_FOR_LOGS: usize = 3;
/// Redraws every live line in place at least this often so lines damaged by stray external output
/// repair themselves automatically.
const FULL_REDRAW: Duration = Duration::from_secs(1);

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
	/// An empty style appends plain text without emitting escape codes.
	pub fn push_styled(&mut self, style: &str, text: &str) -> &mut Self {
		if style.is_empty() || text.is_empty() {
			return self.push(text);
		}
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

	pub fn append(&mut self, other: &Self) -> &mut Self {
		self.styled.push_str(&other.styled);
		self.width += other.width;
		self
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
	drawn_size: Option<Size>,
	resize_overflowed: bool,
	last_full: Option<Instant>,
	unfinished: Vec<u8>,
	mid_line: bool,
	lent: Option<Vec<u8>>,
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

/// Color capability of the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ColorMode {
	None,
	Ansi16,
	Ansi256,
	TrueColor,
}

impl ColorMode {
	fn detect(no_color: &str, term: &str, colorterm: &str) -> Self {
		if !no_color.is_empty() || term.is_empty() || term == "dumb" {
			return Self::None;
		}
		if colorterm.eq_ignore_ascii_case("truecolor") || colorterm.eq_ignore_ascii_case("24bit") {
			return Self::TrueColor;
		}
		match term {
			"linux" | "xterm" | "screen" | "ansi" | "vt100" | "vt220" => Self::Ansi16,
			_ => Self::Ansi256,
		}
	}
}

/// Whether styles may use colors on stderr.
pub fn colors() -> bool {
	color_mode() != ColorMode::None
}

/// Color capability for stderr, honoring `NO_COLOR`, `TERM`, and `COLORTERM`.
pub fn color_mode() -> ColorMode {
	if !io::stderr().is_terminal() {
		return ColorMode::None;
	}
	terminal_color_mode()
}

/// Color capability of the process's terminal (`/dev/tty`), even when stderr is redirected.
pub fn terminal_color_mode() -> ColorMode {
	let var = |name| std::env::var(name).unwrap_or_default();
	ColorMode::detect(&var("NO_COLOR"), &var("TERM"), &var("COLORTERM"))
}

/// Current terminal width in columns when stderr is an interactive terminal, or `None` when piped
/// or dumb.
pub fn terminal_cols() -> Option<usize> {
	let stderr = io::stderr();
	if !stderr.is_terminal() || dumb() {
		return None;
	}
	Some(keyboard::size_fd(stderr.as_fd()).cols)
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
		if let Some(held) = &mut self.lent {
			held.extend_from_slice(buf);
			return;
		}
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
		if self.lent.is_some() {
			return;
		}
		let Some(terminal) = self.stderr.as_ref().or(self.keyboard.as_ref()) else {
			return;
		};
		let mut size = keyboard::size(terminal);
		let mut sigwinch = restore::take_resized();
		let mut pending_above = above;
		for _ in 0..4 {
			if !self.paint_at(pending_above, size, sigwinch) {
				return;
			}
			pending_above = &[];
			let Some(terminal) = self.stderr.as_ref().or(self.keyboard.as_ref()) else {
				return;
			};
			let after_size = keyboard::size(terminal);
			let after_winch = restore::take_resized();
			if after_size == size && !after_winch {
				return;
			}
			// A resize arrived while our write was in flight, so the frame we just wrote may have
			// wrapped or scrolled unexpectedly; clear the viewport on the immediate retry.
			self.resize_overflowed = true;
			size = after_size;
			sigwinch = true;
		}
	}

	fn paint_at(&mut self, above: &[u8], size: Size, sigwinch: bool) -> bool {
		let Some(terminal) = self.stderr.as_ref().or(self.keyboard.as_ref()) else {
			return false;
		};
		if self.keyboard.is_some() && !restore::pending() {
			let mut terminal = terminal;
			let _ = terminal.write_all(above);
			return false;
		}
		let mut lines = self.compose(size);
		let now = Instant::now();
		let size_changed = self.drawn_size.is_some_and(|prev| prev != size);
		let resized = !self.drawn.is_empty() && (sigwinch || size_changed);
		let full_due = !lines.is_empty()
			&& self
				.last_full
				.is_some_and(|at| now.saturating_duration_since(at) >= FULL_REDRAW);
		if above.is_empty() && !full_due && !resized && lines == self.drawn {
			if !self.drawn.is_empty() {
				self.drawn_size = Some(size);
			}
			return false;
		}

		let mut out = b"\x1b[?2026h".to_vec();
		if !resized
			&& self.drawn_size == Some(size)
			&& let Some(above_rows) = rows(above, size.cols)
			&& !self.drawn.is_empty()
			&& !lines.is_empty()
		{
			out.extend(overwrite(
				&self.drawn,
				above,
				above_rows,
				&lines,
				size.cols,
				full_due,
			));
			out.extend_from_slice(b"\x1b[?2026l");
			self.drawn = lines;
			self.mid_line = false;
			if full_due {
				self.last_full = Some(now);
			}
			let mut terminal = terminal;
			let _ = terminal.write_all(&out);
			if self.keyboard.is_some() {
				restore::erase_with(erase(&self.drawn, size.cols));
			}
			return true;
		}

		let wrapped_rows = erase_rows(&self.drawn, size.cols);
		let overflowed_now = !self.drawn.is_empty()
			&& (wrapped_rows >= size.rows
				|| self.drawn.len() >= size.rows
				|| (sigwinch && !size_changed));
		if resized && (overflowed_now || self.resize_overflowed) {
			// When a resize pushed part of the old live block into scrollback (or a subsequent
			// widen/grow pulls those lines back onto the visible viewport), moving up by
			// `erase_rows` cannot reach them. Clear the visible display (keeping scrollback)
			// so no copy of the old box remains above the redrawn one.
			out.extend_from_slice(b"\x1b[H\x1b[2J");
			self.resize_overflowed = true;
			self.mid_line = false;
		} else {
			out.extend(erase(&self.drawn, size.cols));
		}

		self.drawn_size = (!lines.is_empty()).then_some(size);
		if lines.is_empty() {
			self.resize_overflowed = false;
		}
		self.last_full = (!lines.is_empty()).then_some(now);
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
		true
	}
}

/// How many rows whole lines of text take, unless something other than text and SGR styles is in
/// them.
fn rows(text: &[u8], cols: usize) -> Option<usize> {
	let text = std::str::from_utf8(text).ok()?;
	if text.is_empty() {
		return Some(0);
	}
	text.strip_suffix('\n')?
		.split('\n')
		.map(|line| {
			let simple = text::styled(line) == line && !line.contains('\t');
			simple.then(|| text::width(&text::plain(line)).div_ceil(cols.max(1)).max(1))
		})
		.sum()
}

/// Overwrites only the lines that changed (or all lines when `force_all` is true) without clearing
/// the whole block first, eliminating flicker in terminals without synchronized output.
fn overwrite(
	drawn: &[Line],
	above: &[u8],
	above_rows: usize,
	lines: &[Line],
	cols: usize,
	force_all: bool,
) -> Vec<u8> {
	let mut out = String::from("\r");
	if drawn.len() > 1 {
		let _ = write!(out, "\x1b[{}A", drawn.len() - 1);
	}
	for line in String::from_utf8_lossy(above).lines() {
		out.push_str(line);
		let width = text::width(&text::plain(line));
		if width == 0 || !width.is_multiple_of(cols.max(1)) {
			out.push_str("\x1b[K");
		}
		out.push_str("\r\n");
	}
	let mut end = 0;
	for (index, line) in lines.iter().enumerate() {
		if index > 0 {
			out.push_str("\r\n");
		}
		end = line.width;
		if !force_all && above_rows == 0 && drawn.get(index) == Some(line) {
			continue;
		}
		out.push_str(&line.styled);
		if line.width < cols {
			out.push_str("\x1b[K");
		}
	}
	if above_rows + lines.len() < drawn.len() {
		out.push_str("\r\n\x1b[J\x1b[1A");
	}
	out.push('\r');
	if end > 0 {
		let _ = write!(out, "\x1b[{end}C");
	}
	out.into_bytes()
}

/// Width of a line excluding trailing unstyled spaces, which reflowing terminals drop on resize.
fn trimmed_width(line: &Line) -> usize {
	let trailing = line.styled.len() - line.styled.trim_end_matches(' ').len();
	line.width.saturating_sub(trailing)
}

fn erase_rows(drawn: &[Line], cols: usize) -> usize {
	let cols = cols.max(1);
	drawn
		.iter()
		.map(|line| {
			let trimmed = trimmed_width(line);
			if trimmed <= cols {
				return 1;
			}
			let trim_bytes = line.styled.len() - line.styled.trim_end_matches(' ').len();
			let plain = text::plain(&line.styled);
			let plain = &plain[..plain.len().saturating_sub(trim_bytes)];
			text::wrapped_rows(plain, cols)
		})
		.sum()
}

/// A terminal that got narrower has wrapped the lines that were drawn.
pub(crate) fn erase(drawn: &[Line], cols: usize) -> Vec<u8> {
	match erase_rows(drawn, cols) {
		0 => Vec::new(),
		1 => b"\r\x1b[J".to_vec(),
		rows => format!("\r\x1b[{}A\x1b[J", rows - 1).into_bytes(),
	}
}

#[cfg(test)]
mod tests {
	use std::io::Read as _;
	use std::sync::Arc;

	use super::{ColorMode, Line, Live, Painter, Size, erase, overwrite, rows};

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
	fn detects_four_color_tiers() {
		assert_eq!(
			ColorMode::detect("1", "xterm-256color", "truecolor"),
			ColorMode::None
		);
		assert_eq!(ColorMode::detect("", "dumb", "truecolor"), ColorMode::None);
		assert_eq!(
			ColorMode::detect("", "xterm-256color", "truecolor"),
			ColorMode::TrueColor
		);
		assert_eq!(
			ColorMode::detect("", "xterm-256color", ""),
			ColorMode::Ansi256
		);
		assert_eq!(ColorMode::detect("", "linux", ""), ColorMode::Ansi16);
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
		let two = "\r\x1b[1Atwo\x1b[K\r\n\x1b[1mr0\x1b[0m\x1b[K\r\n\x1b[1mr1\x1b[0m\x1b[K\r\x1b[2C";
		assert_eq!(out, format!("one\n{bars}{two}{clear}thr"));
	}

	#[test]
	fn only_changed_lines_are_written_unless_forced() {
		let lines = |texts: &[&str]| -> Vec<Line> {
			let line = |text: &&str| {
				let mut line = Line::default();
				line.push(text);
				line
			};
			texts.iter().map(line).collect()
		};
		let written = |from: &[&str], to: &[&str], force: bool| {
			String::from_utf8(overwrite(&lines(from), b"", 0, &lines(to), 3, force)).expect("text")
		};
		assert_eq!(
			written(&["a", "b", "c"], &["a", "xyz", "c"], false),
			"\r\x1b[2A\r\nxyz\r\n\r\x1b[1C"
		);
		assert_eq!(
			written(&["a", "b"], &["a", "b"], true),
			"\r\x1b[1Aa\x1b[K\r\nb\x1b[K\r\x1b[1C"
		);
		assert_eq!(
			written(&["a", "b"], &["b"], false),
			"\r\x1b[1Ab\x1b[K\r\n\x1b[J\x1b[1A\r\x1b[1C"
		);
		assert_eq!(rows(b"four\n\n\x1b[1mabc\x1b[0m\n", 3), Some(4));
		assert_eq!(rows(b"a\rb\n", 3), None);
	}

	#[test]
	fn erases_what_a_narrower_terminal_wrapped() {
		let mut line = Line::default();
		line.push(&"x".repeat(100));
		assert_eq!(erase(&[line.clone()], 100), b"\r\x1b[J");
		assert_eq!(erase(&[line.clone(), line], 60), b"\r\x1b[3A\x1b[J");
	}

	#[test]
	fn erase_ignores_trailing_unstyled_spaces_and_handles_wide_chars() {
		// Trailing unstyled spaces are dropped by reflowing terminals (foot/alacritty) on resize.
		let mut padded = Line::default();
		padded.push("abc");
		padded.push(&" ".repeat(77));
		assert_eq!(padded.width(), 80);
		assert_eq!(erase(&[padded], 40), b"\r\x1b[J");

		// A styled cursor cell at the end still occupies a column.
		let mut with_cursor = Line::default();
		with_cursor.push(&"a".repeat(40));
		with_cursor.push_styled("7", " ");
		assert_eq!(erase(&[with_cursor], 40), b"\r\x1b[1A\x1b[J");

		// A 2-cell wide character at column 4 of a 5-col terminal wraps to row 2.
		let mut wide = Line::default();
		wide.push("aaaa中");
		assert_eq!(erase(&[wide], 5), b"\r\x1b[1A\x1b[J");
	}

	#[test]
	fn resize_clears_old_box_on_narrow_rewrap_height_change_and_overflow_recovery() {
		struct BoxRows(usize);
		impl Live for BoxRows {
			fn lines(&self, size: Size) -> Vec<Line> {
				let w = size.cols.min(80);
				(0..self.0.min(size.rows))
					.map(|row| {
						let mut line = Line::default();
						let prefix = format!("r{row:02} ");
						line.push(&prefix);
						line.push(&"x".repeat(w.saturating_sub(prefix.len())));
						line
					})
					.collect()
			}
		}

		let (mut shown, terminal) = std::os::unix::net::UnixStream::pair().expect("pair");
		shown.set_nonblocking(true).expect("nonblocking");
		let mut painter = Painter {
			stderr: Some(std::fs::File::from(std::os::fd::OwnedFd::from(terminal))),
			prompt: Some(Arc::new(BoxRows(14))),
			..Painter::default()
		};
		let read_new = |stream: &mut std::os::unix::net::UnixStream| {
			let mut buf = Vec::new();
			let _ = stream.read_to_end(&mut buf);
			String::from_utf8(buf).expect("utf8")
		};

		// 1. Initial draw at 80x40 (14 lines of width 80).
		painter.paint_at(&[], Size { cols: 80, rows: 40 }, false);
		let initial = read_new(&mut shown);
		assert!(!initial.contains("\x1b[2J"));

		// 2. Narrow to 50x40 (14 * 2 = 28 wrapped rows < 40): erases all 28 wrapped rows.
		painter.paint_at(&[], Size { cols: 50, rows: 40 }, true);
		let narrowed = read_new(&mut shown);
		assert!(
			narrowed.contains("\r\x1b[27A\x1b[J"),
			"expected 28-row erase on narrow rewrap, got: {narrowed:?}"
		);

		// 3. Height-only change 50x40 -> 50x30: skips overwrite and erases cleanly.
		painter.paint_at(&[], Size { cols: 50, rows: 30 }, true);
		let shorter = read_new(&mut shown);
		assert!(
			shorter.contains("\r\x1b[13A\x1b[J"),
			"expected full erase on height change, got: {shorter:?}"
		);

		// 4. Narrow to 24x20 where 14 lines of width 50 wrap to 42 rows >= 20: clears viewport.
		painter.paint_at(&[], Size { cols: 24, rows: 20 }, true);
		let overflowed = read_new(&mut shown);
		assert!(
			overflowed.contains("\x1b[H\x1b[2J"),
			"expected viewport clear on overflow, got: {overflowed:?}"
		);

		// 5. Widen back to 80x40: still clears viewport to wipe any lines pulled from scrollback.
		painter.paint_at(&[], Size { cols: 80, rows: 40 }, true);
		let widened = read_new(&mut shown);
		assert!(
			widened.contains("\x1b[H\x1b[2J"),
			"expected viewport clear on widen after overflow, got: {widened:?}"
		);

		// 6. Clearing the live prompt resets resize_overflowed.
		painter.prompt = None;
		painter.paint_at(&[], Size { cols: 80, rows: 40 }, false);
		assert!(!painter.resize_overflowed);
	}
}
