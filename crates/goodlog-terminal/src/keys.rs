const ESC: u8 = 0x1b;
const PASTE_END: &[u8] = b"\x1b[201~";
const MAX_PASTE: usize = 64 << 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Key {
	Text(String),
	Enter,
	Escape,
	Up,
	Down,
	PageUp,
	PageDown,
	Next,
	Previous,
	Backspace,
	Clear,
	Interrupt,
}

#[derive(Default)]
pub(super) struct Keys {
	pending: Vec<u8>,
	pasting: bool,
}

enum Step {
	Key(usize, Key),
	Skip(usize),
	Wait,
}

impl Keys {
	pub(super) fn feed(&mut self, bytes: &[u8]) -> Vec<Key> {
		self.pending.extend_from_slice(bytes);
		let mut out = Vec::new();
		while !self.pending.is_empty() {
			match self.step() {
				Step::Key(used, key) => {
					self.pending.drain(..used);
					out.push(key);
				}
				Step::Skip(used) => {
					self.pending.drain(..used);
				}
				Step::Wait => break,
			}
		}
		out
	}

	pub(super) fn waiting(&self) -> bool {
		!self.pasting && !self.pending.is_empty()
	}

	pub(super) fn timed_out(&mut self) -> Option<Key> {
		if self.pasting {
			return None;
		}
		let pending = std::mem::take(&mut self.pending);
		(pending == [ESC]).then_some(Key::Escape)
	}

	fn step(&mut self) -> Step {
		if self.pasting {
			return self.pasted();
		}
		let input = match self.pending[0] {
			ESC => return self.escape(),
			b'\r' | b'\n' => Key::Enter,
			b'\t' => Key::Next,
			0x08 | 0x7f => Key::Backspace,
			0x15 => Key::Clear,
			0x03 => Key::Interrupt,
			0x00..=0x1f => return Step::Skip(1),
			_ => return self.character(),
		};
		Step::Key(1, input)
	}

	fn escape(&mut self) -> Step {
		let after = match self.pending.get(1) {
			None => return Step::Wait,
			Some(&ESC) => return Step::Key(1, Key::Escape),
			Some(b'[') => 2,
			Some(b'O') => {
				return match self.pending.get(2) {
					None => Step::Wait,
					Some(&last) => arrow(3, last),
				};
			}
			Some(_) => return Step::Skip(2),
		};
		let Some(length) = self.pending[after..]
			.iter()
			.position(|b| (0x40..=0x7e).contains(b))
		else {
			return Step::Wait;
		};
		let end = after + length;
		if &self.pending[after..=end] == b"200~" {
			self.pasting = true;
			return Step::Skip(end + 1);
		}
		if &self.pending[after..=end] == b"5~" {
			return Step::Key(end + 1, Key::PageUp);
		}
		if &self.pending[after..=end] == b"6~" {
			return Step::Key(end + 1, Key::PageDown);
		}
		arrow(end + 1, self.pending[end])
	}

	fn pasted(&mut self) -> Step {
		let Some(end) = self
			.pending
			.windows(PASTE_END.len())
			.position(|w| w == PASTE_END)
		else {
			if self.pending.len() > MAX_PASTE {
				self.pasting = false;
				return Step::Skip(self.pending.len());
			}
			return Step::Wait;
		};
		self.pasting = false;
		let text = String::from_utf8_lossy(&self.pending[..end])
			.replace('\r', "\n")
			.chars()
			.filter(|c| *c == '\n' || !c.is_control())
			.collect();
		Step::Key(end + PASTE_END.len(), Key::Text(text))
	}

	fn character(&self) -> Step {
		let end = self.pending.len().min(4);
		let valid = match std::str::from_utf8(&self.pending[..end]) {
			Ok(text) => text,
			Err(e) if e.valid_up_to() > 0 => {
				std::str::from_utf8(&self.pending[..e.valid_up_to()]).expect("checked above")
			}
			Err(e) if e.error_len().is_none() => return Step::Wait,
			Err(_) => return Step::Skip(1),
		};
		let c = valid.chars().next().expect("not empty");
		if c.is_control() {
			return Step::Skip(c.len_utf8());
		}
		Step::Key(c.len_utf8(), Key::Text(c.to_string()))
	}
}

fn arrow(used: usize, last: u8) -> Step {
	let input = match last {
		b'A' => Key::Up,
		b'B' => Key::Down,
		b'Z' => Key::Previous,
		_ => return Step::Skip(used),
	};
	Step::Key(used, input)
}

#[cfg(test)]
mod tests {
	use super::{Key, Keys};

	fn text(text: &str) -> Key {
		Key::Text(text.to_owned())
	}

	#[test]
	fn a_lone_escape_is_told_from_a_sequence() {
		let mut keys = Keys::default();
		assert_eq!(keys.feed(b"\x1b"), []);
		assert!(keys.waiting());
		assert_eq!(keys.timed_out(), Some(Key::Escape));
		assert_eq!(keys.feed(b"\x1b["), []);
		assert_eq!(keys.feed(b"A"), [Key::Up]);
		assert_eq!(keys.feed(b"\x1bOB"), [Key::Down]);
		assert_eq!(keys.feed(b"\x1b[5~\x1b[6~"), [Key::PageUp, Key::PageDown]);
		assert_eq!(keys.feed(b"\x1b[1;5C\x1b[Z"), [Key::Previous]);
	}

	#[test]
	fn characters_arrive_whole() {
		let mut keys = Keys::default();
		assert_eq!(keys.feed(&[b'a', 0xd0]), [text("a")]);
		assert_eq!(keys.feed(&[0xbf, 0xff, b'b']), [text("\u{43f}"), text("b")]);
		assert!(!keys.waiting());
	}

	#[test]
	fn a_paste_does_not_press_enter() {
		let mut keys = Keys::default();
		assert_eq!(keys.feed(b"\x1b[200~secret\rrm"), []);
		assert!(!keys.waiting());
		assert_eq!(
			keys.feed(b" -rf\x1b[201~\x03"),
			[text("secret\nrm -rf"), Key::Interrupt]
		);
	}
}
