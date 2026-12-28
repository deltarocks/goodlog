#![cfg(unix)]

use std::fs::File;
use std::io::{Read as _, Write as _};
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::os::unix::process::CommandExt as _;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use goodlog_prompt::{Answer, Prompt, Question, ask, lend};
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

#[tokio::test]
#[ignore = "started by the other tests, in a terminal of its own"]
async fn asks_for_resize() {
	let prompt = Prompt {
		source: vec![
			"ssh host: web-1".to_owned(),
			"polkit agent".to_owned(),
			"polkit daemon".to_owned(),
		],
		title: "Password".to_owned(),
		message: "Authentication is required to start transient unit 'remowt-fleet.service'."
			.to_owned(),
		details: vec![
			(
				"Action".to_owned(),
				"org.freedesktop.systemd1.manage-units".to_owned(),
			),
			(
				"Subject".to_owned(),
				"command: run0 --background= --unit=remowt-fleet.service --privileged".to_owned(),
			),
			("Identity".to_owned(), "user: op 1000".to_owned()),
		],
	};
	let _ = goodlog_terminal::writer().write_all(b"deploying web-1\n");
	match ask(&prompt, Question::Text { echo: false }).await {
		Ok(Answer::Entered(text)) => println!("answer: {text}"),
		Ok(_) => println!("answer: another"),
		Err(e) => println!("answer: {e}"),
	}
}

#[tokio::test]
#[ignore = "started by the other tests, in a terminal of its own"]
async fn lends() {
	std::thread::spawn(|| {
		for line in 0..100_000 {
			let _ = goodlog_terminal::writer().write_all(format!("log line {line}.\n").as_bytes());
			goodlog_terminal::repaint();
			std::thread::sleep(Duration::from_millis(5));
		}
	});
	std::thread::sleep(Duration::from_millis(100));
	let lent = lend().await.expect("a terminal");
	let terminal = || lent.terminal().expect("a terminal");
	let status = Command::new("sh")
		.args([
			"-c",
			"printf EDITOR-BEGIN; stty raw -echo; sleep 1; printf EDITOR-END",
		])
		.stdin(terminal())
		.stdout(terminal())
		.stderr(terminal())
		.spawn()
		.expect("sh");
	let prompt = Prompt {
		title: "Password".to_owned(),
		..Prompt::default()
	};
	let asked = ask(&prompt, Question::Text { echo: false });
	let editor = tokio::task::spawn_blocking(move || {
		let mut status = status;
		assert!(status.wait().expect("sh ends").success());
		drop(lent);
	});
	let (answer, edited) = tokio::join!(asked, editor);
	edited.expect("edited");
	assert!(matches!(answer, Ok(Answer::Entered(_))));
}

struct Asked {
	child: Child,
	terminal: File,
	shown: Receiver<Vec<u8>>,
	seen: String,
	before: libc::termios,
	keep_open: OwnedFd,
	expected_rows: u16,
}

impl Asked {
	fn start() -> Self {
		Self::start_test("asks", 80, 24)
	}

	fn start_test(test_name: &str, cols: u16, rows: u16) -> Self {
		let size = Winsize {
			ws_row: rows,
			ws_col: cols,
			ws_xpixel: 0,
			ws_ypixel: 0,
		};
		let pty = openpty(&size, None).expect("a pty");
		let before = tcgetattr(&pty.slave).expect("termios").into();
		let mut command = Command::new(std::env::current_exe().expect("test binary"));
		command
			.args(["--exact", test_name, "--ignored", "--nocapture"])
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
			expected_rows: rows,
		}
	}

	fn resize(&mut self, cols: u16, rows: u16) {
		let size = Winsize {
			ws_row: rows,
			ws_col: cols,
			ws_xpixel: 0,
			ws_ypixel: 0,
		};
		// SAFETY: TIOCSWINSZ takes a pointer to a valid Winsize.
		let rc = unsafe { libc::ioctl(self.terminal.as_raw_fd(), libc::TIOCSWINSZ, &size) };
		assert_eq!(
			rc,
			0,
			"TIOCSWINSZ failed: {}",
			std::io::Error::last_os_error()
		);
		self.expected_rows = rows;
	}

	fn wait_for(&mut self, text: &str) {
		while !self.seen.contains(text) {
			let more = self.shown.recv_timeout(STEP);
			let more = more.unwrap_or_else(|e| panic!("no {text:?} in {:?}: {e}", self.seen));
			self.seen.push_str(&String::from_utf8_lossy(&more));
		}
	}

	fn drain(&mut self, idle: Duration) -> String {
		while let Ok(more) = self.shown.recv_timeout(idle) {
			self.seen.push_str(&String::from_utf8_lossy(&more));
		}
		std::mem::take(&mut self.seen)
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
		assert_eq!(rows, self.expected_rows);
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
fn an_editor_has_the_terminal_alone_and_no_log_is_lost() {
	let mut lent = Asked::start_test("lends", 80, 24);
	lent.wait_for("Password");
	lent.terminal.write_all(b"x\r").expect("typed");
	let (seen, _) = lent.end();
	let (before, rest) = seen.split_once("EDITOR-BEGIN").expect("begun");
	let (during, after) = rest.split_once("EDITOR-END").expect("ended");
	assert_eq!(during, "");
	assert!(before.contains("log line 1."), "{before:?}");
	assert!(after.contains("Password"));
	for line in 0..150 {
		let text = format!("log line {line}.");
		assert_eq!(seen.matches(&text).count(), 1, "{text}");
	}
}

#[tokio::test]
#[ignore = "started by the other tests, in a terminal of its own"]
async fn lends_then_killed() {
	let lent = lend().await.expect("a terminal");
	let mut term = lent.terminal().expect("a terminal");
	let mut raw = tcgetattr(&term).expect("termios");
	raw.local_flags
		.remove(nix::sys::termios::LocalFlags::ECHO | nix::sys::termios::LocalFlags::ICANON);
	nix::sys::termios::tcsetattr(&term, nix::sys::termios::SetArg::TCSAFLUSH, &raw).expect("raw");
	term.write_all(b"LENT-READY").expect("ready");
	std::thread::sleep(Duration::from_secs(60));
	drop(lent);
}

#[test]
fn a_killed_process_while_lent_restores_the_terminal() {
	let mut lent = Asked::start_test("lends_then_killed", 80, 24);
	lent.wait_for("LENT-READY");
	let pid = Pid::from_raw(lent.child.id().cast_signed());
	kill(pid, Signal::SIGTERM).expect("killed");
	let (seen, _) = lent.end();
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

/// Minimal reflowing terminal grid (modelling foot / alacritty line wrapping on shrink and
/// scrollback pull-back on widen/grow) used to verify mid-prompt resizes leave no duplicate box.
struct ReflowScreen {
	cols: usize,
	rows: usize,
	/// Logical lines: (chars, hard_ended). Scrollback lives before the bottom `rows` physical rows.
	scrollback: Vec<Vec<char>>,
	grid: Vec<Vec<char>>,
	/// Row wrapped flags (true if this row continues onto the next row).
	scrollback_wrapped: Vec<bool>,
	wrapped: Vec<bool>,
	row: usize,
	col: usize,
	pending_wrap: bool,
}

impl ReflowScreen {
	fn new(cols: usize, rows: usize) -> Self {
		Self {
			cols,
			rows,
			scrollback: Vec::new(),
			grid: vec![vec![' '; cols]; rows],
			scrollback_wrapped: Vec::new(),
			wrapped: vec![false; rows],
			row: 0,
			col: 0,
			pending_wrap: false,
		}
	}

	fn scroll_up(&mut self) {
		let top = self.grid.remove(0);
		let top_w = self.wrapped.remove(0);
		self.scrollback.push(top);
		self.scrollback_wrapped.push(top_w);
		self.grid.push(vec![' '; self.cols]);
		self.wrapped.push(false);
	}

	fn newline(&mut self) {
		self.pending_wrap = false;
		if self.row + 1 >= self.rows {
			self.scroll_up();
		} else {
			self.row += 1;
		}
	}

	fn put_char(&mut self, ch: char) {
		if self.pending_wrap {
			self.wrapped[self.row] = true;
			self.col = 0;
			self.newline();
		}
		if self.col < self.cols {
			self.grid[self.row][self.col] = ch;
		}
		if self.col + 1 >= self.cols {
			self.pending_wrap = true;
		} else {
			self.col += 1;
		}
	}

	fn feed(&mut self, text: &str) {
		let mut chars = text.chars().peekable();
		while let Some(ch) = chars.next() {
			match ch {
				'\r' => {
					self.col = 0;
					self.pending_wrap = false;
				}
				'\n' => self.newline(),
				'\x1b' => {
					if chars.peek() == Some(&'[') {
						chars.next();
						let mut params = String::new();
						let mut cmd = '\0';
						for c in chars.by_ref() {
							if ('@'..='~').contains(&c) {
								cmd = c;
								break;
							}
							params.push(c);
						}
						let n = params.parse::<usize>().ok();
						match cmd {
							'A' => {
								self.pending_wrap = false;
								self.row = self.row.saturating_sub(n.unwrap_or(1).max(1));
							}
							'C' => {
								self.pending_wrap = false;
								self.col = (self.col + n.unwrap_or(1).max(1))
									.min(self.cols.saturating_sub(1));
							}
							'H' => {
								self.pending_wrap = false;
								self.row = 0;
								self.col = 0;
							}
							'J' => match n.unwrap_or(0) {
								0 => {
									for c in self.col..self.cols {
										self.grid[self.row][c] = ' ';
									}
									self.wrapped[self.row] = false;
									for r in (self.row + 1)..self.rows {
										self.grid[r].fill(' ');
										self.wrapped[r] = false;
									}
								}
								2 => {
									for r in 0..self.rows {
										self.grid[r].fill(' ');
										self.wrapped[r] = false;
									}
								}
								_ => {}
							},
							'K' => {
								for c in self.col..self.cols {
									self.grid[self.row][c] = ' ';
								}
							}
							_ => {}
						}
					}
				}
				c if !c.is_control() => self.put_char(c),
				_ => {}
			}
		}
	}

	fn resize(&mut self, new_cols: usize, new_rows: usize) {
		// Reconstruct logical lines up through the cursor row, tracking cursor offset.
		let mut all_rows: Vec<(Vec<char>, bool)> = self
			.scrollback
			.drain(..)
			.zip(self.scrollback_wrapped.drain(..))
			.collect();
		let cursor_abs_row = all_rows.len() + self.row;
		let cursor_col = if self.pending_wrap {
			self.cols
		} else {
			self.col
		};
		let used_grid = (0..self.rows)
			.rev()
			.find(|&r| r <= self.row || self.grid[r].iter().any(|&c| c != ' '))
			.map_or(0, |r| r + 1);
		for r in 0..used_grid {
			all_rows.push((self.grid[r].clone(), self.wrapped[r]));
		}

		// Join soft-wrapped physical rows into logical lines and re-wrap at `new_cols`.
		let mut new_phys: Vec<(Vec<char>, bool)> = Vec::new();
		let mut new_cursor = (0usize, 0usize);
		let mut i = 0;
		while i < all_rows.len() {
			let mut logical: Vec<char> = Vec::new();
			let mut cursor_offset: Option<usize> = None;
			loop {
				let (ref row_chars, is_wrapped) = all_rows[i];
				if i == cursor_abs_row {
					cursor_offset = Some(logical.len() + cursor_col);
				}
				if is_wrapped {
					logical.extend_from_slice(row_chars);
				} else {
					let end = row_chars
						.iter()
						.rposition(|&c| c != ' ')
						.map_or(0, |p| p + 1);
					logical.extend_from_slice(&row_chars[..end]);
				}
				i += 1;
				if !is_wrapped || i >= all_rows.len() {
					break;
				}
			}
			let chunks = logical.len().div_ceil(new_cols).max(1);
			for c in 0..chunks {
				let start = c * new_cols;
				let end = ((c + 1) * new_cols).min(logical.len());
				let mut row_chars = vec![' '; new_cols];
				row_chars[..(end - start)].copy_from_slice(&logical[start..end]);
				let wrapped = c + 1 < chunks;
				if let Some(off) = cursor_offset
					&& off >= start && (off < start + new_cols || c + 1 == chunks)
				{
					new_cursor = (
						new_phys.len(),
						(off - start).min(new_cols.saturating_sub(1)),
					);
				}
				new_phys.push((row_chars, wrapped));
			}
		}

		// Keep the bottom `new_rows` on the visible viewport (pulling from scrollback if grown).
		let visible_start = new_phys.len().saturating_sub(new_rows);
		for (row_chars, w) in new_phys.drain(..visible_start) {
			self.scrollback.push(row_chars);
			self.scrollback_wrapped.push(w);
		}
		self.grid = Vec::with_capacity(new_rows);
		self.wrapped = Vec::with_capacity(new_rows);
		for (row_chars, w) in new_phys {
			self.grid.push(row_chars);
			self.wrapped.push(w);
		}
		while self.grid.len() < new_rows {
			self.grid.push(vec![' '; new_cols]);
			self.wrapped.push(false);
		}
		self.cols = new_cols;
		self.rows = new_rows;
		self.row = new_cursor.0.saturating_sub(visible_start).min(new_rows - 1);
		self.col = new_cursor.1.min(new_cols - 1);
		self.pending_wrap = false;
	}

	fn visible_text(&self) -> String {
		self.grid
			.iter()
			.map(|r| r.iter().collect::<String>().trim_end().to_owned())
			.collect::<Vec<_>>()
			.join("\n")
	}
}

#[test]
fn resizing_mid_prompt_clears_old_box_and_redraws() {
	let mut asked = Asked::start_test("asks_for_resize", 80, 24);
	asked.wait_for("Confirm");
	let mut screen = ReflowScreen::new(80, 24);
	let chunk = asked.drain(Duration::from_millis(150));
	screen.feed(&chunk);
	let outer_tops = |text: &str| text.lines().filter(|l| l.starts_with('╭')).count();
	let outer_bottoms = |text: &str| text.lines().filter(|l| l.starts_with('╰')).count();

	let initial = screen.visible_text();
	assert_eq!(
		initial.matches("Password").count(),
		1,
		"initial:\n{initial}"
	);
	assert_eq!(outer_tops(&initial), 1, "initial:\n{initial}");
	assert_eq!(outer_bottoms(&initial), 1, "initial:\n{initial}");

	// Shrink narrower so the 80-col box rewraps and overflows the 24-row viewport into scrollback.
	screen.resize(44, 24);
	asked.resize(44, 24);
	asked.wait_for("Password");
	let chunk = asked.drain(Duration::from_millis(250));
	screen.feed(&chunk);
	let narrowed = screen.visible_text();
	assert_eq!(
		narrowed.matches("Password").count(),
		1,
		"narrowed:\n{narrowed}"
	);
	assert_eq!(
		narrowed.matches("ssh host: web-1").count(),
		1,
		"duplicate header after narrow:\n{narrowed}"
	);
	assert!(
		outer_tops(&narrowed) <= 1,
		"duplicate top border after narrow:\n{narrowed}"
	);

	// Shrink vertically as well.
	screen.resize(44, 16);
	asked.resize(44, 16);
	asked.wait_for("Password");
	let chunk = asked.drain(Duration::from_millis(250));
	screen.feed(&chunk);
	let shorter = screen.visible_text();
	assert_eq!(
		shorter.matches("Password").count(),
		1,
		"shorter:\n{shorter}"
	);
	assert!(
		outer_tops(&shorter) <= 1,
		"duplicate top border after shrink:\n{shorter}"
	);

	// Widen and grow back to 80x24: ReflowScreen pulls old overflowed lines from scrollback onto
	// the viewport just like foot/alacritty; goodlog must clear them so only one box is shown.
	screen.resize(80, 24);
	asked.resize(80, 24);
	asked.wait_for("Confirm");
	let chunk = asked.drain(Duration::from_millis(250));
	screen.feed(&chunk);
	let widened = screen.visible_text();
	assert_eq!(
		widened.matches("Password").count(),
		1,
		"widened:\n{widened}"
	);
	assert_eq!(
		widened.matches("ssh host: web-1").count(),
		1,
		"duplicate header after widen:\n{widened}"
	);
	assert_eq!(
		outer_tops(&widened),
		1,
		"duplicate top border after widen:\n{widened}"
	);
	assert_eq!(
		outer_bottoms(&widened),
		1,
		"duplicate bottom border after widen:\n{widened}"
	);

	// Typing and confirming the password still works cleanly after all resizes.
	write!(asked.terminal, "{SECRET}").expect("typed");
	asked.wait_for(&"•".repeat(SECRET.len()));
	asked.terminal.write_all(b"\r").expect("typed");
	let (seen, answer) = asked.end();
	assert!(answer.contains(&format!("answer: {SECRET}")), "{answer}");
	assert!(!seen.contains(SECRET));
	assert!(seen.contains("\x1b[?2004l\x1b[?25h"), "{seen:?}");
}
