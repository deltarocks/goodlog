use std::fs::File;
use std::io::{self, Write as _};
use std::os::fd::AsRawFd as _;

use nix::sys::termios::tcgetattr;

use crate::keyboard::{foreground, size};
use crate::{erase, painter, restore};

/// The whole terminal, for a program that draws all of it, such as an editor.
///
/// Until it is dropped, what goes through [`writer`](crate::writer) is held back and no live lines
/// are drawn. Then all of it appears, and the terminal has the modes that it had, including on
/// exit or terminating signals.
pub struct Lent {
	terminal: File,
}

impl Lent {
	/// Fails without a terminal, in the background, and while a keyboard is open.
	pub fn take() -> io::Result<Self> {
		let terminal = foreground()?;
		let before = tcgetattr(&terminal)?;
		let mut painter = painter();
		if painter.keyboard.is_some() || painter.lent.is_some() {
			return Err(io::Error::other("the terminal is in use"));
		}
		(&terminal).write_all(&erase(&painter.drawn, size(&terminal).cols))?;
		painter.drawn.clear();
		painter.drawn_size = None;
		painter.resize_overflowed = false;
		painter.lent = Some(Vec::new());
		restore::prepare(terminal.as_raw_fd(), before.into(), Vec::new(), false);
		drop(painter);
		Ok(Self { terminal })
	}

	/// For the stdin, stdout and stderr of the program.
	pub fn terminal(&self) -> io::Result<File> {
		self.terminal.try_clone()
	}
}

impl Drop for Lent {
	fn drop(&mut self) {
		let mut painter = painter();
		restore::now();
		let held = painter.lent.take().unwrap_or_default();
		painter.print(&held);
		painter.paint(&[]);
	}
}
