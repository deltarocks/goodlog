use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

pub fn width(text: &str) -> usize {
	text.width()
}

/// The longest start of the text that fits.
pub fn head(text: &str, width: usize) -> &str {
	let mut used = 0;
	for (at, c) in text.char_indices() {
		used += c.width().unwrap_or(0);
		if used > width {
			return &text[..at];
		}
	}
	text
}

/// The longest end of the text that fits.
pub fn tail(text: &str, width: usize) -> &str {
	let mut used = 0;
	for (at, c) in text.char_indices().rev() {
		used += c.width().unwrap_or(0);
		if used > width {
			return &text[at + c.len_utf8()..];
		}
	}
	text
}

pub fn cut(text: &str, width: usize) -> String {
	if text.width() <= width {
		return text.to_owned();
	}
	let mut out = head(text, width.saturating_sub(3)).to_owned();
	out.push_str(&"..."[..width.min(3)]);
	out
}

pub fn wrap(text: &str, width: usize, max: usize) -> Vec<String> {
	if text.is_empty() {
		return Vec::new();
	}
	let width = width.max(2);
	let mut out = Vec::new();
	for line in text.split('\n') {
		let mut rest = line.trim_end();
		loop {
			let fits = head(rest, width);
			if fits.len() == rest.len() {
				out.push(rest.to_owned());
				break;
			}
			let at = match fits.rfind(' ') {
				_ if rest[fits.len()..].starts_with(' ') => fits.len(),
				Some(space) if space > 0 => space,
				_ => fits.len(),
			};
			out.push(rest[..at].trim_end().to_owned());
			rest = rest[at..].trim_start();
		}
	}
	if out.len() > max {
		out.truncate(max);
		if let Some(last) = out.last_mut() {
			*last = format!("{}...", head(last, width.saturating_sub(3)));
		}
	}
	out
}

/// Takes out escape sequences and other control characters. Line breaks become spaces.
pub fn plain(text: &str) -> String {
	let mut out = String::with_capacity(text.len());
	let mut chars = text.chars().peekable();
	while let Some(c) = chars.next() {
		match c {
			'\x1b' if chars.peek() == Some(&'[') => {
				chars.next();
				chars.by_ref().find(|c| ('\x40'..='\x7e').contains(c));
			}
			'\n' | '\t' => out.push(' '),
			c if c.is_control() => {}
			c => out.push(c),
		}
	}
	out
}

#[cfg(test)]
mod tests {
	use super::{cut, plain, tail, wrap};

	#[test]
	fn wraps_at_words() {
		assert_eq!(wrap("one two three", 8, 9), ["one two", "three"]);
		assert_eq!(wrap("abcdefgh", 3, 9), ["abc", "def", "gh"]);
		assert_eq!(wrap("a b c d", 3, 1), ["..."]);
		assert_eq!(wrap("one\n\ntwo", 9, 9), ["one", "", "two"]);
	}

	#[test]
	fn measures_columns() {
		assert_eq!(cut("\u{4f60}\u{4f60}\u{4f60}", 5), "\u{4f60}...");
		assert_eq!(tail("abcdef", 3), "def");
	}

	#[test]
	fn leaves_no_escapes() {
		assert_eq!(plain("\x1b[1;31mred\x1b[0m\nx\r"), "red x");
	}
}
