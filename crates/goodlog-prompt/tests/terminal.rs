#![cfg(unix)]

use std::fs::File;
use std::io::{Read as _, Write as _};
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::os::unix::process::CommandExt as _;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use goodlog_prompt::{Answer, Prompt, Question, ask};
use nix::libc;
use nix::pty::{Winsize, openpty};
use nix::sys::signal::{Signal, kill};
use nix::sys::termios::tcgetattr;
use nix::unistd::{Pid, setsid};

const STEP: Duration = Duration::from_secs(20);
const SECRET: &str = "hunter2";

#[tokio::test]
#[ignore = "started by the other tests, in a terminal of its own"]
async fn asks() {
	let prompt = Prompt {
		title: "Password".to_owned(),
		..Prompt::default()
	};
	std::thread::spawn(|| {
		loop {
			let _ = goodlog_terminal::writer().write_all(b"a log line\n");
			std::thread::sleep(Duration::from_millis(20));
		}
	});
	match ask(&prompt, Question::Text { echo: false }).await {
		Ok(Answer::Entered(text)) => println!("answer: {text}"),
		Ok(_) => println!("answer: another"),
		Err(e) => println!("answer: {e}"),
	}
}

struct Asked {
	child: Child,
	terminal: File,
	shown: Receiver<Vec<u8>>,
	seen: String,
	before: libc::termios,
	keep_open: OwnedFd,
}

impl Asked {
	fn start() -> Self {
		let size = Winsize {
			ws_row: 24,
			ws_col: 80,
			ws_xpixel: 0,
			ws_ypixel: 0,
		};
		let pty = openpty(&size, None).expect("a pty");
		let before = tcgetattr(&pty.slave).expect("termios").into();
		let mut command = Command::new(std::env::current_exe().expect("test binary"));
		command
			.args(["--exact", "asks", "--ignored", "--nocapture"])
			.env("TERM", "xterm")
			.stdin(Stdio::null())
			.stdout(Stdio::piped())
			.stderr(pty.slave.try_clone().expect("clone"));
		// SAFETY: only makes system calls.
		unsafe {
			command.pre_exec(|| {
				setsid()?;
				if libc::ioctl(2, libc::TIOCSCTTY, 0) != 0 {
					return Err(std::io::Error::last_os_error());
				}
				Ok(())
			});
		}
		let child = command.spawn().expect("the test binary starts");
		let terminal = File::from(pty.master);
		let mut reader = terminal.try_clone().expect("clone");
		let (tx, shown) = channel();
		std::thread::spawn(move || {
			let mut buf = [0; 4096];
			while let Ok(read @ 1..) = reader.read(&mut buf) {
				if tx.send(buf[..read].to_vec()).is_err() {
					break;
				}
			}
		});
		Self {
			child,
			terminal,
			shown,
			seen: String::new(),
			before,
			keep_open: pty.slave,
		}
	}

	fn wait_for(&mut self, text: &str) {
		while !self.seen.contains(text) {
			let more = self.shown.recv_timeout(STEP);
			let more = more.unwrap_or_else(|e| panic!("no {text:?} in {:?}: {e}", self.seen));
			self.seen.push_str(&String::from_utf8_lossy(&more));
		}
	}

	fn end(mut self) -> (String, String) {
		self.child.wait().expect("the child ends");
		while let Ok(more) = self.shown.recv_timeout(Duration::from_millis(100)) {
			self.seen.push_str(&String::from_utf8_lossy(&more));
		}
		let after: libc::termios = tcgetattr(&self.keep_open).expect("termios").into();
		assert_eq!(after.c_lflag, self.before.c_lflag);
		assert_eq!(after.c_iflag, self.before.c_iflag);
		// SAFETY: the ioctl fills a winsize.
		let rows = unsafe {
			let mut size: Winsize = std::mem::zeroed();
			libc::ioctl(self.terminal.as_raw_fd(), libc::TIOCGWINSZ, &mut size);
			size.ws_row
		};
		assert_eq!(rows, 24);
		let mut answer = String::new();
		let mut stdout = self.child.stdout.take().expect("piped");
		stdout.read_to_string(&mut answer).expect("stdout");
		(self.seen, answer)
	}
}

#[test]
fn a_password_is_answered_but_never_shown() {
	let mut asked = Asked::start();
	asked.wait_for("Password");
	asked.seen.clear();
	asked.wait_for("a log line");
	write!(asked.terminal, "{SECRET}").expect("typed");
	asked.wait_for(&"\u{2022}".repeat(SECRET.len()));
	asked.terminal.write_all(b"\r").expect("typed");
	let (seen, answer) = asked.end();
	assert!(answer.contains(&format!("answer: {SECRET}")), "{answer}");
	assert!(!seen.contains(SECRET));
	assert!(seen.contains("\x1b[?2004l\x1b[?25h"), "{seen:?}");
}

#[test]
fn a_killed_process_restores_the_terminal() {
	let mut asked = Asked::start();
	asked.wait_for("Password");
	let pid = Pid::from_raw(asked.child.id().cast_signed());
	kill(pid, Signal::SIGTERM).expect("killed");
	let (seen, answer) = asked.end();
	assert!(!answer.contains("answer"), "{answer}");
	assert!(seen.contains("\x1b[?2004l\x1b[?25h"), "{seen:?}");
}
