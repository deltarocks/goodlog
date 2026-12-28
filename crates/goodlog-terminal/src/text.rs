use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

pub fn width(text: &str) -> usize {
	text.width()
}

/// How many terminal rows plain (un-styled) text occupies after wrapping at `cols`,
/// accounting for wide characters that wrap before the right margin.
pub(crate) fn wrapped_rows(plain: &str, cols: usize) -> usize {
	let cols = cols.max(1);
	let mut rows = 1usize;
	let mut col = 0usize;
	for ch in plain.chars() {
		let w = ch.width().unwrap_or(0);
		if w == 0 {
			continue;
		}
		if col + w > cols {
			rows += 1;
			col = w.min(cols);
		} else {
			col += w;
		}
	}
	rows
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

/// Truncates `text` to `width` display columns using a single-column ellipsis (`…`).
pub fn ellipsis(text: &str, width: usize) -> String {
	if text.width() <= width {
		return text.to_owned();
	}
	if width == 0 {
		return String::new();
	}
	let mut out = head(text, width.saturating_sub(1)).to_owned();
	out.push('\u{2026}');
	out
}

/// Shortens a `::`-separated Rust target path to fit in `width` display columns, preserving the
/// most specific trailing module name.
pub fn shorten_target(target: &str, width: usize) -> String {
	if width == 0 {
		return String::new();
	}
	if target.width() <= width {
		return target.to_owned();
	}
	let parts: Vec<&str> = target.split("::").collect();
	if parts.len() > 1 {
		for abbrev in 1..parts.len() {
			let mut candidate = String::new();
			for (i, part) in parts.iter().enumerate() {
				if i > 0 {
					candidate.push_str("::");
				}
				if i < abbrev {
					if let Some(c) = part.chars().next() {
						candidate.push(c);
					}
				} else {
					candidate.push_str(part);
				}
			}
			if candidate.width() <= width {
				return candidate;
			}
		}
		let last = *parts.last().expect("parts is non-empty");
		if last.width() < width {
			return format!("\u{2026}{last}");
		}
		if width > 1 {
			return format!("\u{2026}{}", tail(last, width - 1));
		}
		return "\u{2026}".to_owned();
	}
	ellipsis(target, width)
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
	visible(text, |_| {})
}

/// Like [`plain`], but keeps SGR color/style sequences (`\x1b[...m`).
pub fn styled(text: &str) -> String {
	let mut out = String::with_capacity(text.len());
	let mut rest = text;
	while let Some(at) = rest.find("\x1b[") {
		let (before, from) = rest.split_at(at);
		out.push_str(&plain(before));
		let end = from[2..].find(|c| ('\x40'..='\x7e').contains(&c));
		let Some(end) = end.map(|end| end + 2) else {
			return out;
		};
		let after = end + 1;
		if from.as_bytes()[end] == b'm' {
			out.push_str(&from[..after]);
		}
		rest = &from[after..];
	}
	out.push_str(&plain(rest));
	out
}

/// Wraps one line of styled text at spaces, keeping active SGR styles across line breaks and
/// leaving single long tokens (such as store paths) unbroken so they can be copied.
pub fn wrap_styled(text: &str, max_width: usize) -> Vec<String> {
	let mut out = Vec::new();
	let mut line = String::new();
	let mut used = 0;
	let mut active = String::new();
	for word in text.split_inclusive(' ') {
		let shown = plain(word);
		if used > 0 && used + shown.trim_end().width() > max_width && !shown.trim_end().is_empty() {
			let mut done = line.trim_end().to_owned();
			if !active.is_empty() {
				done.push_str("\x1b[0m");
			}
			out.push(done);
			line.clone_from(&active);
			used = 0;
		}
		line.push_str(word);
		used += shown.width();
		visible(word, |style| {
			if matches!(style, "\x1b[0m" | "\x1b[m") {
				active.clear();
			} else {
				active.push_str(style);
			}
		});
	}
	if !active.is_empty() {
		line.push_str("\x1b[0m");
	}
	out.push(line);
	out
}

fn visible(text: &str, mut style: impl FnMut(&str)) -> String {
	let mut out = String::with_capacity(text.len());
	let mut chars = text.char_indices().peekable();
	while let Some((at, c)) = chars.next() {
		match c {
			'\x1b' if chars.next_if(|(_, c)| *c == '[').is_some() => {
				if let Some((end, 'm')) =
					chars.by_ref().find(|(_, c)| ('\x40'..='\x7e').contains(c))
				{
					style(&text[at..=end]);
				}
			}
			'\x1b' if chars.next_if(|(_, c)| *c == ']').is_some() => {
				while let Some((_, c)) = chars.next() {
					if c == '\x07' || (c == '\x1b' && chars.next_if(|(_, c)| *c == '\\').is_some())
					{
						break;
					}
				}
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
	use super::{cut, plain, styled, tail, wrap, wrap_styled};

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
		assert_eq!(plain("\x1b]8;;http://a\x1b\\link\x1b]8;;\x07"), "link");
	}

	#[test]
	fn keeps_styles_across_lines() {
		let text = styled("\x1b[2Jone \x1b[31mtwo three\x1b[0m four\r");
		assert_eq!(text, "one \x1b[31mtwo three\x1b[0m four");
		assert_eq!(
			wrap_styled(&text, 8),
			["one \x1b[31mtwo\x1b[0m", "\x1b[31mthree\x1b[0m", "four"]
		);
		assert_eq!(
			wrap_styled("  a /long/path b", 6),
			["  a", "/long/path", "b"]
		);
		assert_eq!(wrap_styled("", 6), [""]);
	}
}
