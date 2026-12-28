use std::fs::{File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd as _, AsRawFd as _, BorrowedFd};
use std::os::unix::fs::OpenOptionsExt as _;

use nix::errno::Errno;
use nix::libc;
use nix::poll::{PollFd, PollFlags, poll};
use nix::sys::signal::{Signal, killpg};
use nix::sys::termios::{
	InputFlags, LocalFlags, SetArg, SpecialCharacterIndices, tcgetattr, tcsetattr,
};
use nix::unistd::{getpgrp, tcgetpgrp};

use crate::keys::{Key, Keys};
use crate::{Size, dumb, erase, painter, restore};

const ESCAPE_MS: u8 = 50;
const RESIZE_MS: u8 = 200;

pub(crate) fn foreground() -> io::Result<File> {
	if dumb() {
		return Err(io::Error::other("the terminal can't show a prompt"));
	}
	let terminal = OpenOptions::new()
		.read(true)
		.write(true)
		.custom_flags(libc::O_NOCTTY)
		.open("/dev/tty")
		.map_err(|e| io::Error::new(e.kind(), format!("no terminal: {e}")))?;
	if tcgetpgrp(&terminal)? != getpgrp() {
		return Err(io::Error::other("not in the foreground of the terminal"));
	}
	Ok(terminal)
}

pub(crate) fn size(terminal: &File) -> Size {
	size_fd(terminal.as_fd())
}

pub(crate) fn size_fd(terminal: BorrowedFd<'_>) -> Size {
	let mut size = MaybeUninit::<libc::winsize>::zeroed();
	// SAFETY: the ioctl fills a winsize, which may also be all zeros.
	let size = unsafe {
		libc::ioctl(terminal.as_raw_fd(), libc::TIOCGWINSZ, size.as_mut_ptr());
		size.assume_init()
	};
	if size.ws_col == 0 || size.ws_row == 0 {
		return Size { cols: 80, rows: 24 };
	}
	Size {
		cols: size.ws_col.into(),
		rows: size.ws_row.into(),
	}
}

#[derive(Debug, PartialEq, Eq)]
pub enum Pressed {
	Keys(Vec<Key>),
	Ended,
}

/// The keys of the terminal, taken from everything else until it is dropped.
///
/// They come from the terminal of the process, not from its stdin. What was typed before is
/// dropped. The terminal is also restored when the process exits, or is ended by a signal that it
/// doesn't handle.
pub struct Keyboard {
	terminal: File,
	keys: Keys,
}

impl Keyboard {
	/// Fails without a terminal, in the background, and while another keyboard is open.
	pub fn open() -> io::Result<Self> {
		let terminal = foreground()?;

		let original = tcgetattr(&terminal)?;
		let mut raw = original.clone();
		raw.input_flags
			.remove(InputFlags::ICRNL | InputFlags::INLCR | InputFlags::IGNCR | InputFlags::IXON);
		raw.local_flags.remove(
			LocalFlags::ICANON
				| LocalFlags::ECHO
				| LocalFlags::ECHONL
				| LocalFlags::ISIG
				| LocalFlags::IEXTEN,
		);
		raw.control_chars[SpecialCharacterIndices::VMIN as usize] = 1;
		raw.control_chars[SpecialCharacterIndices::VTIME as usize] = 0;

		let mut painter = painter();
		if painter.keyboard.is_some() || painter.lent.is_some() {
			return Err(io::Error::other("the keyboard is in use"));
		}
		painter.keyboard = Some(terminal.try_clone()?);
		let cols = size(&terminal).cols;
		restore::prepare(
			terminal.as_raw_fd(),
			original.into(),
			erase(&painter.drawn, cols),
			true,
		);
		drop(painter);
		let keyboard = Self {
			terminal,
			keys: Keys::default(),
		};
		tcsetattr(&keyboard.terminal, SetArg::TCSAFLUSH, &raw)?;
		(&keyboard.terminal).write_all(restore::HIDE)?;
		Ok(keyboard)
	}

	/// Returns without keys now and then, for repainting after the terminal changed its size.
	/// Ends when `cancelled` is closed or can be read.
	pub fn wait(&mut self, cancelled: BorrowedFd<'_>) -> io::Result<Pressed> {
		let timeout = if self.keys.waiting() {
			ESCAPE_MS
		} else {
			RESIZE_MS
		};
		let mut fds = [
			PollFd::new(self.terminal.as_fd(), PollFlags::POLLIN),
			PollFd::new(cancelled, PollFlags::POLLIN),
		];
		match poll(&mut fds, timeout) {
			Ok(_) | Err(Errno::EINTR) => {}
			Err(e) => return Err(e.into()),
		}
		let [readable, ended] = fds.map(|fd| fd.any().unwrap_or(false));
		if ended {
			return Ok(Pressed::Ended);
		}
		if !readable {
			return Ok(Pressed::Keys(self.keys.timed_out().into_iter().collect()));
		}
		let mut buf = [0; 1024];
		match self.terminal.read(&mut buf) {
			Ok(0) => Err(io::ErrorKind::UnexpectedEof.into()),
			Ok(read) => Ok(Pressed::Keys(self.keys.feed(&buf[..read]))),
			Err(e) if e.kind() == io::ErrorKind::Interrupted => Ok(Pressed::Keys(Vec::new())),
			Err(e) => Err(e),
		}
	}

	/// Gives the terminal back and does what Ctrl+C does without a prompt.
	pub fn interrupt(self) -> io::Result<()> {
		drop(self);
		Ok(killpg(getpgrp(), Signal::SIGINT)?)
	}
}

impl Drop for Keyboard {
	fn drop(&mut self) {
		let mut painter = painter();
		restore::now();
		painter.keyboard = None;
		painter.drawn.clear();
		painter.paint(&[]);
	}
}
