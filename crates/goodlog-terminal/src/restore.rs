use std::io;
use std::mem::MaybeUninit;
use std::os::fd::RawFd;
use std::ptr;
use std::sync::Once;
use std::sync::atomic::{AtomicPtr, Ordering};

use nix::libc;

const SIGNALS: [libc::c_int; 5] = [
	libc::SIGHUP,
	libc::SIGINT,
	libc::SIGQUIT,
	libc::SIGTERM,
	libc::SIGABRT,
];
const SHOW: &[u8] = b"\x1b[?2004l\x1b[?25h";
pub(crate) const HIDE: &[u8] = b"\x1b[?2004h\x1b[?25l";

struct Undo {
	terminal: RawFd,
	termios: libc::termios,
	bytes: Vec<u8>,
}

static ACTIVE: AtomicPtr<Undo> = AtomicPtr::new(ptr::null_mut());
static AT_EXIT: Once = Once::new();

pub(crate) fn pending() -> bool {
	!ACTIVE.load(Ordering::Acquire).is_null()
}

pub(crate) fn prepare(terminal: RawFd, termios: libc::termios, erase: Vec<u8>) {
	AT_EXIT.call_once(|| {
		// SAFETY: the function stays valid, and only does what a signal handler may do.
		unsafe { libc::atexit(at_exit) };
	});
	replace(Undo {
		terminal,
		termios,
		bytes: with_show(erase),
	});
	replace_handlers(libc::SIG_DFL, ours());
}

/// The caller holds the lock of the terminal, so only a signal or the exit can come between.
pub(crate) fn erase_with(erase: Vec<u8>) {
	let active = ACTIVE.swap(ptr::null_mut(), Ordering::AcqRel);
	if active.is_null() {
		return;
	}
	// SAFETY: it came from Box::into_raw, and swapping it out made this the only owner.
	let mut undo = *unsafe { Box::from_raw(active) };
	undo.bytes = with_show(erase);
	replace(undo);
}

pub(crate) fn now() {
	let active = undo();
	if !active.is_null() {
		// SAFETY: as above.
		drop(unsafe { Box::from_raw(active) });
	}
	replace_handlers(ours(), libc::SIG_DFL);
}

fn with_show(mut erase: Vec<u8>) -> Vec<u8> {
	erase.extend_from_slice(SHOW);
	erase
}

fn replace(undo: Undo) {
	let before = ACTIVE.swap(Box::into_raw(Box::new(undo)), Ordering::AcqRel);
	if !before.is_null() {
		// SAFETY: as above.
		drop(unsafe { Box::from_raw(before) });
	}
}

/// Only calls what a signal handler may call.
fn undo() -> *mut Undo {
	let active = ACTIVE.swap(ptr::null_mut(), Ordering::AcqRel);
	// SAFETY: what was swapped out belongs to this caller alone, and is not freed before it is
	// returned. The file descriptor is open while ACTIVE is set.
	if let Some(undo) = unsafe { active.as_ref() } {
		unsafe {
			libc::write(undo.terminal, undo.bytes.as_ptr().cast(), undo.bytes.len());
			libc::tcsetattr(undo.terminal, libc::TCSAFLUSH, &undo.termios);
		}
	}
	active
}

extern "C" fn at_exit() {
	undo();
}

extern "C" fn on_signal(signal: libc::c_int) {
	undo();
	// SAFETY: both may be called in a signal handler.
	unsafe {
		libc::signal(signal, libc::SIG_DFL);
		libc::raise(signal);
	}
}

fn handler_of(signal: libc::c_int) -> io::Result<libc::sighandler_t> {
	let mut now = MaybeUninit::<libc::sigaction>::zeroed();
	// SAFETY: without a new action it only reads the current one.
	unsafe {
		if libc::sigaction(signal, ptr::null(), now.as_mut_ptr()) != 0 {
			return Err(io::Error::last_os_error());
		}
		Ok(now.assume_init().sa_sigaction)
	}
}

fn ours() -> libc::sighandler_t {
	on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t
}

fn replace_handlers(from: libc::sighandler_t, to: libc::sighandler_t) {
	for signal in SIGNALS {
		if handler_of(signal).is_ok_and(|now| now == from) {
			// SAFETY: the handler only does what a signal handler may do.
			unsafe { libc::signal(signal, to) };
		}
	}
}
