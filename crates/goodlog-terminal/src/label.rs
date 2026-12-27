//! How logs and progress bars name a tracing span and classify its generic fields.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::Line;
use crate::style::Palette;
use crate::text::{ellipsis, plain, width};

/// Internal span extension recording anti-double-counted transferred bytes for a span so
/// `goodlog-subscriber` can include total transferred bytes in closing log summaries.
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct TransferredBytes(AtomicU64);

impl TransferredBytes {
	pub fn new() -> Self {
		Self(AtomicU64::new(0))
	}

	pub fn store(&self, bytes: u64) {
		self.0.store(bytes, Ordering::Relaxed);
	}

	pub fn load(&self) -> u64 {
		self.0.load(Ordering::Relaxed)
	}
}

const STORE: &str = "/nix/store/";
const HASH: usize = 33;

const ENDPOINT_KEYS: &[&str] = &["on", "host", "builder", "from", "to"];
const DEP_LINK_KEYS: &[&str] = &["needed_by", "dep_of"];

/// Explicit `unit` field classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Unit {
	#[default]
	Unspecified,
	Bytes,
	Other,
}

/// The name of a span, its identifying value, endpoint metadata, and remaining fields.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Label {
	name: String,
	value: String,
	value_key: String,
	from: Option<String>,
	to: Option<String>,
	host: Option<String>,
	dep_link: Option<String>,
	chain: Option<String>,
	rest: Vec<(String, String)>,
	unit: Unit,
	failed: bool,
	cancelled: bool,
	has_attempt: bool,
}

impl Label {
	pub fn new(name: &str, fields: Vec<(String, String)>) -> Self {
		let mut label = Self {
			name: plain(name),
			..Self::default()
		};
		label.record(fields);
		label
	}

	/// Records fields onto this span label.
	///
	/// * `unit = "bytes"` (or `"B"`) marks byte-scale sizes/rates; any other `unit` disables byte
	///   detection.
	/// * Non-empty `error` marks the span as failed.
	/// * `on`/`host`/`builder` and `from`/`to` populate the endpoint badge (and can also serve as
	///   the identifying value if no other identifying field is present, such as `evaluating host=db`).
	/// * `needed_by`/`dep_of`/`for` and `chain` provide optional string dependency-chain fallbacks.
	/// * The first non-numeric, non-struct field (excluding metadata keys) becomes the span's
	///   identifying value, with `/nix/store/<hash>-...drv` stripped to the derivation name.
	pub fn record(&mut self, fields: Vec<(String, String)>) {
		let mut pending_endpoints: Vec<(String, String)> = Vec::new();
		for (key, raw_value) in fields {
			let value = plain(&raw_value);
			if key == "error" && !value.is_empty() {
				self.failed = true;
			}
			if key == "attempt" && !value.is_empty() {
				self.has_attempt = true;
			}
			if key == "cancelled" || key == "canceled" {
				if value.eq_ignore_ascii_case("true") {
					self.cancelled = true;
				}
				continue;
			}
			if key == "unit" {
				self.unit = if value.eq_ignore_ascii_case("bytes") || value == "B" {
					Unit::Bytes
				} else {
					Unit::Other
				};
				continue;
			}
			if key == "chain" {
				if !value.is_empty() {
					self.chain = Some(value);
				}
				continue;
			}
			if DEP_LINK_KEYS.contains(&key.as_str()) {
				if !value.is_empty() {
					self.dep_link = Some(value);
				}
				continue;
			}
			if ENDPOINT_KEYS.contains(&key.as_str()) {
				if !value.is_empty() {
					match key.as_str() {
						"from" => self.from = Some(value.clone()),
						"to" => self.to = Some(value.clone()),
						"on" | "host" | "builder" => self.host = Some(value.clone()),
						_ => {}
					}
					pending_endpoints.push((key, value));
				}
				continue;
			}
			if self.value.is_empty() && identifies(&value) {
				self.value = short(&value).to_owned();
				self.value_key = key;
			} else {
				self.rest.retain(|(known, _)| *known != key);
				self.rest.push((key, value));
			}
		}

		// If the span had no non-endpoint identifying field (e.g. `evaluating host="database"` or
		// `delivering to="eu-west-1"`), promote the endpoint value as the span's display value so
		// logs and bars can still tell spans of that kind apart!
		if self.value.is_empty()
			&& let Some((key, value)) = pending_endpoints.into_iter().next()
			&& identifies(&value)
		{
			self.value = short(&value).to_owned();
			self.value_key = key;
		}
	}

	pub fn name(&self) -> &str {
		&self.name
	}

	pub fn value(&self) -> &str {
		&self.value
	}

	pub fn value_key(&self) -> &str {
		&self.value_key
	}

	pub fn unit(&self) -> Unit {
		self.unit
	}

	pub fn explicit_bytes(&self) -> bool {
		self.unit == Unit::Bytes
	}

	pub fn failed(&self) -> bool {
		self.failed
	}

	pub fn cancelled(&self) -> bool {
		self.cancelled
	}

	pub fn has_attempt(&self) -> bool {
		self.has_attempt
	}

	/// The full recorded `error` field, if non-empty.
	pub fn error(&self) -> Option<&str> {
		self.rest
			.iter()
			.rev()
			.find(|(k, v)| k == "error" && !v.is_empty())
			.map(|(_, v)| v.as_str())
	}

	pub fn dep_link(&self) -> Option<&str> {
		self.dep_link.as_deref()
	}

	pub fn inline_chain(&self, suppress_dep_link: bool) -> Option<&str> {
		self.chain.as_deref().or_else(|| {
			(!suppress_dep_link)
				.then_some(self.dep_link.as_deref())
				.flatten()
		})
	}

	/// True when the span carries a transfer endpoint or `file` field.
	pub fn has_transfer_fields(&self) -> bool {
		self.from.is_some() || self.to.is_some() || self.value_key == "file"
	}

	/// Compact endpoint badge (`@build-01`, `cache → build-02`, `← cache`, `→ eu-west-1`), omitted if
	/// the endpoint is already the span's primary identifying value. Leaves a space after every
	/// arrow glyph so wide glyphs in Iosevka never collide with the next character.
	pub fn endpoint_badge(&self) -> Option<String> {
		match (&self.from, &self.to, &self.host) {
			(Some(f), Some(t), _) => Some(format!("{f} \u{2192} {t}")),
			(Some(f), None, _) if self.value_key != "from" => Some(format!("\u{2190} {f}")),
			(None, Some(t), _) if self.value_key != "to" => Some(format!("\u{2192} {t}")),
			(None, None, Some(h))
				if !matches!(self.value_key.as_str(), "on" | "host" | "builder") =>
			{
				Some(format!("@{h}"))
			}
			_ => None,
		}
	}

	/// Fields not promoted to the identifying value or endpoint badge.
	pub fn rest(&self) -> &[(String, String)] {
		&self.rest
	}

	/// All metadata fields (rest + endpoint + optional dep_link/chain) for log lines so logs
	/// never silently drop structured fields.
	pub fn log_fields(&self) -> Vec<(String, String)> {
		let mut out = self.rest.clone();
		if let Some(ref dep) = self.dep_link {
			out.push(("needed_by".to_owned(), dep.clone()));
		}
		if let Some(ref ch) = self.chain {
			out.push(("chain".to_owned(), ch.clone()));
		}
		if let Some(ref h) = self.host
			&& !matches!(self.value_key.as_str(), "on" | "host" | "builder")
		{
			out.push(("on".to_owned(), h.clone()));
		}
		if let Some(ref f) = self.from
			&& self.value_key != "from"
		{
			out.push(("from".to_owned(), f.clone()));
		}
		if let Some(ref t) = self.to
			&& self.value_key != "to"
		{
			out.push(("to".to_owned(), t.clone()));
		}
		out
	}

	pub fn own(&self) -> &str {
		if self.value.is_empty() {
			&self.name
		} else {
			&self.value
		}
	}

	pub fn width(&self) -> usize {
		width(&self.name)
			+ if self.value.is_empty() {
				0
			} else {
				1 + width(&self.value)
			}
	}

	/// Renders `<name> <value>` in calm styles (`muted` verb + `bold` subject), dropping the verb
	/// before truncating the identifying value when space is tight.
	pub fn render_line(&self, p: Palette, name_style: &str, value_style: &str, max: usize) -> Line {
		let mut line = Line::default();
		if max == 0 {
			return line;
		}
		if !self.value.is_empty() && self.width() <= max {
			line.push_styled(name_style, &self.name).push(" ");
			line.push_styled(value_style, &self.value);
		} else {
			let style = if self.value.is_empty() {
				name_style
			} else {
				value_style
			};
			line.push_styled(style, &ellipsis(self.own(), max));
		}
		let _ = p;
		line
	}
}

fn identifies(value: &str) -> bool {
	!value.is_empty()
		&& !value.contains(['{', '(', '['])
		&& !value.bytes().all(|b| b.is_ascii_digit())
}

/// Strips `/nix/store/<32-char-hash>-` and trailing `.drv` when present; leaves other text intact.
fn short(value: &str) -> &str {
	let name = value
		.strip_prefix(STORE)
		.and_then(|path| path.get(HASH..))
		.unwrap_or(value);
	name.strip_suffix(".drv").unwrap_or(name)
}

/// Shortens any `/nix/store/<32-char-hash>-name` substrings inside a status message (such as a
/// failure reason in the progress tree) to `name`, collapsing newlines into single spaces.
pub fn shorten_store_paths(text: &str) -> String {
	let mut out = String::with_capacity(text.len());
	let mut rest = text;
	while let Some(at) = rest.find(STORE) {
		out.push_str(&rest[..at]);
		let after_prefix = &rest[at + STORE.len()..];
		let bytes = after_prefix.as_bytes();
		if bytes.len() >= HASH
			&& bytes[HASH - 1] == b'-'
			&& bytes[..HASH - 1].iter().all(u8::is_ascii_alphanumeric)
		{
			rest = &after_prefix[HASH..];
		} else {
			out.push_str(STORE);
			rest = after_prefix;
		}
	}
	out.push_str(rest);
	// Collapse newlines/tabs into single spaces so status reasons stay one crisp line.
	let mut single = String::with_capacity(out.len());
	let mut prev_space = false;
	for ch in out.chars() {
		if ch.is_whitespace() {
			if !prev_space && !single.is_empty() {
				single.push(' ');
				prev_space = true;
			}
		} else {
			single.push(ch);
			prev_space = false;
		}
	}
	single.trim_end().to_owned()
}

/// Formats `key=value` pairs with calm muted keys and clean quoting.
pub fn format_fields(p: Palette, fields: &[(String, String)]) -> String {
	let mut out = String::new();
	for (key, value) in fields {
		if !out.is_empty() {
			out.push_str("  ");
		}
		push_styled_str(&mut out, p.field_key, key);
		push_styled_str(&mut out, p.field_eq, "=");
		let formatted = if value.is_empty()
			|| value
				.chars()
				.any(|c| c.is_whitespace() || c == '"' || c.is_control())
		{
			format!("{value:?}")
		} else {
			value.clone()
		};
		push_styled_str(&mut out, p.field_val, &formatted);
	}
	out
}

fn push_styled_str(out: &mut String, style: &str, text: &str) {
	if style.is_empty() || text.is_empty() {
		out.push_str(text);
	} else {
		out.push_str("\x1b[");
		out.push_str(style);
		out.push('m');
		out.push_str(text);
		out.push_str("\x1b[0m");
	}
}

#[cfg(test)]
mod tests {
	use super::{Label, Unit};
	use crate::ColorMode;
	use crate::style::Palette;

	fn label(name: &str, fields: &[(&str, &str)]) -> Label {
		let own = |(k, v): &(&str, &str)| ((*k).to_owned(), (*v).to_owned());
		Label::new(name, fields.iter().map(own).collect())
	}

	#[test]
	fn identifies_first_meaningful_field_and_strips_store_path() {
		let drv = "/nix/store/00000000000000000000000000000000-zlib-1.3.drv";
		let b = label(
			"building",
			&[("round", "2"), ("drv", drv), ("on", "build-01")],
		);
		let p = Palette::for_mode(ColorMode::None);
		assert_eq!(b.render_line(p, "", "", 40).styled(), "building zlib-1.3");
		assert_eq!(b.render_line(p, "", "", 12).styled(), "zlib-1.3");
		assert_eq!(b.render_line(p, "", "", 6).styled(), "zlib-\u{2026}");
		assert_eq!(b.endpoint_badge().as_deref(), Some("@build-01"));
		assert_eq!(b.rest(), &[("round".to_owned(), "2".to_owned())]);
	}

	#[test]
	fn handles_arbitrary_field_names_and_explicit_units() {
		let t = label("transferring", &[("name", "glibc-2.42"), ("unit", "bytes")]);
		assert_eq!(t.value(), "glibc-2.42");
		assert_eq!(t.unit(), Unit::Bytes);

		let f = label("scanning", &[("dir", "/src"), ("unit", "files")]);
		assert_eq!(f.value(), "/src");
		assert_eq!(f.unit(), Unit::Other);

		let e = label("evaluating", &[("host", "database")]);
		assert_eq!(e.value(), "database");
		assert_eq!(e.endpoint_badge(), None);

		let mut c = label("activating", &[("host", "db-1"), ("cancelled", "false")]);
		assert!(!c.cancelled());
		assert_eq!(c.value(), "db-1");
		c.record(vec![("cancelled".to_owned(), "true".to_owned())]);
		assert!(c.cancelled());

		let err = "failed copying /nix/store/0123456789abcdef0123456789abcdef-openssl-3.6.0.tar.gz\nto build-02";
		assert_eq!(
			super::shorten_store_paths(err),
			"failed copying openssl-3.6.0.tar.gz to build-02"
		);
	}
}
