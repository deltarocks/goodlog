//! Streaming log tree with deduplicated span-named left column, semantic levels, calm rails,
//! ANSI-preserving wrap, and closing tallies.

use std::fmt::Debug;
use std::io::Write as _;
use std::sync::{
	Arc, Mutex, OnceLock,
	atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

use goodlog_terminal::label::{Label, TransferredBytes, format_fields};
use goodlog_terminal::style::Palette;
use goodlog_terminal::text::{plain, shorten_target, styled, wrap_styled};
use goodlog_terminal::{ColorMode, Line, color_mode, terminal_cols};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::{LookupSpan, SpanRef};

const MAX_LABEL: usize = 28;
const MIN_LABEL: usize = 14;
const NARROW: usize = 60;
const MAX_KINDS: usize = 4;

const START: &str = "\u{256d}";
const INSIDE: &str = "\u{2502}";
const END: &str = "\u{2570}";

#[derive(Default)]
struct Fields {
	message: String,
	rest: Vec<(String, String)>,
}

impl Fields {
	fn push(&mut self, field: &Field, value: String) {
		if field.name() == "message" {
			self.message = value;
		} else {
			self.rest.push((field.name().to_owned(), value));
		}
	}
}

impl Visit for Fields {
	fn record_str(&mut self, field: &Field, value: &str) {
		self.push(field, value.to_owned());
	}

	fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
		self.push(field, format!("{value:?}"));
	}
}

struct FailedAttempt {
	name: String,
	value: String,
	/// Innermost failed span kinds counted during this failed attempt.
	inner_failed: Vec<String>,
	/// Skipped/cancelled descendant count recorded during this failed attempt.
	skipped: usize,
}

struct SpanData {
	label: Mutex<Label>,
	created: Instant,
	entered: OnceLock<Instant>,
	opened: AtomicBool,
	failed: AtomicBool,
	has_failed_child: AtomicBool,
	cancelled: AtomicBool,
	inside: Mutex<Vec<Tally>>,
	/// Failed direct child attempts under this span, so a succeeding retry under the *exact same*
	/// parent span clears their failure & skipped counts without ever crossing to another job.
	failed_attempts: Mutex<Vec<FailedAttempt>>,
	/// Innermost failed span kinds accumulated inside this span (rolled up if this span fails).
	own_failed_kinds: Mutex<Vec<String>>,
	skipped: AtomicUsize,
	transferred_bytes: AtomicU64,
}

/// How many descendant spans of one name ended inside this span.
struct Tally {
	name: String,
	ended: usize,
	failed: usize,
}

fn add_tally(tallies: &mut Vec<Tally>, name: &str, ended: usize, failed: usize) {
	if let Some(tally) = tallies.iter_mut().find(|t| t.name == name) {
		tally.ended += ended;
		tally.failed += failed;
	} else {
		tallies.push(Tally {
			name: name.to_owned(),
			ended,
			failed,
		});
	}
}

impl SpanData {
	fn label(&self) -> Label {
		self.label.lock().unwrap_or_else(|e| e.into_inner()).clone()
	}
}

fn level_tag(level: Level) -> &'static str {
	match level {
		Level::ERROR => "ERR",
		Level::WARN => "WRN",
		Level::INFO => "INF",
		Level::DEBUG => "DBG",
		Level::TRACE => "TRC",
	}
}

fn fmt_dur(d: Duration) -> String {
	let seconds = d.as_secs();
	if seconds >= 3600 {
		format!("{}h{:02}m", seconds / 3600, seconds / 60 % 60)
	} else if seconds >= 60 {
		format!("{}m{:02}s", seconds / 60, seconds % 60)
	} else if seconds >= 1 {
		format!("{:.1}s", d.as_secs_f64())
	} else if d.as_millis() >= 1 {
		format!("{}ms", d.as_millis())
	} else {
		format!("{}us", d.as_micros())
	}
}

#[derive(Clone, PartialEq, Eq)]
enum Source {
	Span(Id),
	Target(&'static str),
}

pub struct TreeLayer<W> {
	writer: W,
	mode: ColorMode,
	palette: Palette,
	cols_override: Option<Option<usize>>,
	last: Mutex<Option<Source>>,
}

struct Page {
	mode: ColorMode,
	palette: Palette,
	cols: Option<usize>,
	out: String,
}

impl Page {
	fn paint(&self, style: &str, text: &str) -> String {
		if style.is_empty() || text.is_empty() {
			text.to_owned()
		} else {
			format!("\x1b[{style}m{text}\x1b[0m")
		}
	}

	/// Width of the left span-name column, or `None` on narrow terminals (< 60 cols).
	fn column(&self) -> Option<usize> {
		match self.cols {
			None => Some(MAX_LABEL),
			Some(..NARROW) => None,
			Some(cols) => Some((cols / 4).clamp(MIN_LABEL, MAX_LABEL)),
		}
	}

	fn start(
		&self,
		name: &Line,
		level: Option<Level>,
		depth: usize,
		leaf: &str,
		leaf_style: &str,
	) -> Line {
		let mut line = Line::default();
		let p = self.palette;
		if let Some(col) = self.column() {
			line.push(&" ".repeat(col.saturating_sub(name.width())))
				.append(name)
				.push(" ")
				.push_styled(p.border, INSIDE)
				.push(" ");
		}
		match level {
			Some(lvl) => {
				let style = match lvl {
					Level::ERROR => p.error,
					Level::WARN => p.warn,
					Level::INFO => p.info,
					Level::DEBUG => p.subtle,
					Level::TRACE => p.border,
				};
				line.push_styled(style, level_tag(lvl)).push(" ");
			}
			None => {
				line.push("    ");
			}
		}
		if depth > 0 {
			for _ in 0..depth.saturating_sub(1) {
				line.push_styled(p.border, INSIDE).push(" ");
			}
			line.push_styled(leaf_style, leaf).push(" ");
		}
		line
	}

	fn row(
		&mut self,
		name: Option<&Line>,
		level: Option<Level>,
		depth: usize,
		leaf: &str,
		leaf_style: &str,
		text: &str,
	) {
		let most = self.cols.map_or(usize::MAX, |cols| (cols / 8).max(2));
		let depth = depth.min(most);
		let empty = Line::default();
		let start = self.start(name.unwrap_or(&empty), level, depth, leaf, leaf_style);
		let cont_leaf = if leaf == END { " " } else { INSIDE };
		let after = self.start(&empty, None, depth, cont_leaf, self.palette.border);

		let text = match name {
			Some(name) if self.column().is_none() => {
				if text.is_empty() {
					name.styled().to_owned()
				} else {
					format!("{} {text}", name.styled())
				}
			}
			_ => text.to_owned(),
		};

		let room = self.cols.map_or(usize::MAX, |cols| {
			cols.saturating_sub(start.width()).max(12)
		});

		let mut first = true;
		for raw_line in text.split('\n') {
			let cleaned = if self.mode == ColorMode::None {
				plain(raw_line)
			} else {
				styled(raw_line)
			};
			for wrapped in wrap_styled(&cleaned, room) {
				let prefix = if first { &start } else { &after };
				let rendered = format!("{}{wrapped}", prefix.styled());
				self.out.push_str(rendered.trim_end());
				self.out.push('\n');
				first = false;
			}
		}
	}
}

impl<W> TreeLayer<W> {
	pub fn new(writer: W) -> Self {
		let mode = color_mode();
		Self {
			writer,
			mode,
			palette: Palette::for_mode(mode),
			cols_override: None,
			last: Mutex::new(None),
		}
	}

	#[cfg(test)]
	fn with_test_config(writer: W, mode: ColorMode, cols: Option<usize>) -> Self {
		Self {
			writer,
			mode,
			palette: Palette::for_mode(mode),
			cols_override: Some(cols),
			last: Mutex::new(None),
		}
	}

	fn page(&self) -> Page {
		Page {
			mode: self.mode,
			palette: self.palette,
			cols: self.cols_override.unwrap_or_else(terminal_cols),
			out: String::new(),
		}
	}
}

/// Prints any ancestor spans that have not opened yet. Returns `(depth, last_just_opened)`.
fn open<S>(page: &mut Page, scope: &[SpanRef<'_, S>], with_last: bool) -> (usize, bool)
where
	S: for<'a> LookupSpan<'a>,
{
	let mut depth = 0usize;
	let mut opened = false;
	for (index, span) in scope.iter().enumerate() {
		let extensions = span.extensions();
		let Some(data) = extensions.get::<SpanData>() else {
			continue;
		};
		depth += 1;
		opened = !data.opened.swap(true, Ordering::Relaxed);
		if opened && (with_last || index + 1 < scope.len()) {
			let label = data.label();
			let col = page.column().unwrap_or(MAX_LABEL);
			let name =
				label.render_line(page.palette, page.palette.subtle, page.palette.muted, col);
			let rest = format_fields(page.palette, &label.log_fields());
			let leaf_style = if data.failed.load(Ordering::Relaxed) {
				page.palette.error
			} else {
				page.palette.accent
			};
			page.row(Some(&name), None, depth, START, leaf_style, &rest);
		}
	}
	(depth, opened)
}

impl<S, W> Layer<S> for TreeLayer<W>
where
	S: Subscriber + for<'a> LookupSpan<'a>,
	W: for<'a> MakeWriter<'a> + 'static,
{
	fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
		let span = ctx.span(id).expect("new span exists");
		let mut fields = Fields::default();
		attrs.record(&mut fields);
		let label = Label::new(span.name(), fields.rest);
		span.extensions_mut().insert(SpanData {
			failed: AtomicBool::new(label.failed()),
			has_failed_child: AtomicBool::new(false),
			cancelled: AtomicBool::new(label.cancelled()),
			label: Mutex::new(label),
			created: Instant::now(),
			entered: OnceLock::new(),
			opened: AtomicBool::new(false),
			inside: Mutex::default(),
			failed_attempts: Mutex::default(),
			own_failed_kinds: Mutex::default(),
			skipped: AtomicUsize::new(0),
			transferred_bytes: AtomicU64::new(0),
		});
	}

	fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
		let Some(span) = ctx.span(id) else { return };
		let mut fields = Fields::default();
		values.record(&mut fields);
		if let Some(data) = span.extensions().get::<SpanData>() {
			let mut label = data.label.lock().unwrap_or_else(|e| e.into_inner());
			label.record(fields.rest);
			data.failed.fetch_or(label.failed(), Ordering::Relaxed);
			data.cancelled
				.fetch_or(label.cancelled(), Ordering::Relaxed);
		}
	}

	fn on_enter(&self, id: &Id, ctx: Context<'_, S>) {
		let Some(span) = ctx.span(id) else { return };
		let now = Instant::now();
		for ancestor in span.scope() {
			let extensions = ancestor.extensions();
			let Some(data) = extensions.get::<SpanData>() else {
				continue;
			};
			if data.entered.set(now).is_err() {
				break;
			}
		}
	}

	fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
		let mut event_fields = Fields::default();
		event.record(&mut event_fields);
		let meta = event.metadata();
		let level = *meta.level();
		let scope: Vec<_> = ctx
			.event_scope(event)
			.map(|scope| scope.from_root().collect())
			.unwrap_or_default();

		let mut page = self.page();
		let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
		let (depth, opened) = open(&mut page, &scope, false);
		let col = page.column().unwrap_or(MAX_LABEL);
		let mut extra = Vec::new();

		let (source, name) = match scope.last() {
			Some(span) => {
				let extensions = span.extensions();
				let data = extensions.get::<SpanData>();
				if level == Level::ERROR
					&& let Some(data) = data
				{
					data.failed.store(true, Ordering::Relaxed);
				}
				let label = data.map(SpanData::label).unwrap_or_default();
				if opened {
					extra = label.log_fields();
				}
				let line =
					label.render_line(page.palette, page.palette.subtle, page.palette.muted, col);
				(Source::Span(span.id()), line)
			}
			None => {
				let mut line = Line::default();
				line.push_styled(page.palette.subtle, &shorten_target(meta.target(), col));
				(Source::Target(meta.target()), line)
			}
		};
		let again = !opened && last.as_ref() == Some(&source);

		let raw_msg = event_fields.message.trim_end();
		let has_ansi = raw_msg.contains('\x1b');
		let mut message = match level {
			Level::ERROR if !has_ansi => page.paint(page.palette.error_text, raw_msg),
			Level::WARN if !has_ansi => page.paint(page.palette.warn_text, raw_msg),
			Level::DEBUG => {
				let plain_msg = page.paint(page.palette.muted, &plain_lines(raw_msg));
				if !scope.is_empty() {
					format!(
						"{} {plain_msg}",
						page.paint(page.palette.subtle, meta.target())
					)
				} else {
					plain_msg
				}
			}
			Level::TRACE => {
				let plain_msg = page.paint(page.palette.subtle, &plain_lines(raw_msg));
				if !scope.is_empty() {
					format!(
						"{} {plain_msg}",
						page.paint(page.palette.border, meta.target())
					)
				} else {
					plain_msg
				}
			}
			_ => raw_msg.to_owned(),
		};

		event_fields.rest.extend(extra);
		if !event_fields.rest.is_empty() {
			let rest = format_fields(page.palette, &event_fields.rest);
			let first = message.find('\n').unwrap_or(message.len());
			let gap = if first == 0 { "" } else { "  " };
			message.insert_str(first, &format!("{gap}{rest}"));
		}

		let (leaf, leaf_style) = if opened {
			(
				START,
				if level == Level::ERROR {
					page.palette.error
				} else {
					page.palette.accent
				},
			)
		} else {
			(INSIDE, page.palette.border)
		};

		page.row(
			(!again).then_some(&name),
			Some(level),
			depth,
			leaf,
			leaf_style,
			&message,
		);
		*last = Some(source);
		let _ = self.writer.make_writer().write_all(page.out.as_bytes());
	}

	fn on_close(&self, id: Id, ctx: Context<'_, S>) {
		let Some(span) = ctx.span(&id) else { return };
		let extensions = span.extensions();
		let Some(data) = extensions.get::<SpanData>() else {
			return;
		};
		let failed = data.failed.load(Ordering::Relaxed);
		let has_failed_child = data.has_failed_child.load(Ordering::Relaxed);
		let cancelled = data.cancelled.load(Ordering::Relaxed);
		let label = data.label();
		let inside = std::mem::take(&mut *data.inside.lock().unwrap_or_else(|e| e.into_inner()));
		let mut own_failed_kinds = std::mem::take(
			&mut *data
				.own_failed_kinds
				.lock()
				.unwrap_or_else(|e| e.into_inner()),
		);
		let child_skipped = data.skipped.load(Ordering::Relaxed);
		let own_bytes = extensions
			.get::<Arc<TransferredBytes>>()
			.map_or(0, |b| b.load());
		let child_bytes = data.transferred_bytes.load(Ordering::Relaxed);
		let total_bytes = own_bytes.saturating_add(child_bytes);
		let ran =
			data.entered.get().is_some() || own_bytes > 0 || child_bytes > 0 || !inside.is_empty();
		let skipped = !failed && (cancelled || !ran);
		if let Some(parent) = span.parent()
			&& let Some(parent_data) = parent.extensions().get::<SpanData>()
		{
			let mut tallies = parent_data.inside.lock().unwrap_or_else(|e| e.into_inner());
			let mut parent_attempts = parent_data
				.failed_attempts
				.lock()
				.unwrap_or_else(|e| e.into_inner());
			let mut parent_failed_kinds = parent_data
				.own_failed_kinds
				.lock()
				.unwrap_or_else(|e| e.into_inner());

			if skipped {
				parent_data.skipped.fetch_add(1, Ordering::Relaxed);
			} else if failed {
				// Count only innermost failures so an enclosing parent does not inflate the count.
				let count_failure = usize::from(!has_failed_child);
				parent_data.has_failed_child.store(true, Ordering::Relaxed);
				add_tally(&mut tallies, label.name(), 1, count_failure);
				if count_failure > 0 {
					own_failed_kinds.push(label.name().to_owned());
				}
				if !label.value().is_empty() || label.has_attempt() {
					parent_attempts.push(FailedAttempt {
						name: label.name().to_owned(),
						value: label.value().to_owned(),
						inner_failed: own_failed_kinds.clone(),
						skipped: child_skipped,
					});
				}
			} else {
				add_tally(&mut tallies, label.name(), 1, 0);
				// Scoped retry recovery: clear earlier failed attempt(s) ONLY under this exact
				// same parent span (never across separate jobs/hosts!).
				if !label.value().is_empty() || label.has_attempt() {
					let mut recovered_failed: Vec<String> = Vec::new();
					let mut recovered_skipped = 0usize;
					parent_attempts.retain(|att| {
						if att.name == label.name() && att.value == label.value() {
							recovered_failed.extend(att.inner_failed.iter().cloned());
							recovered_skipped += att.skipped;
							false
						} else {
							true
						}
					});
					for kind_name in recovered_failed {
						if let Some(tally) = tallies.iter_mut().find(|t| t.name == kind_name) {
							tally.failed = tally.failed.saturating_sub(1);
						}
						if let Some(pos) = parent_failed_kinds.iter().position(|k| *k == kind_name)
						{
							parent_failed_kinds.remove(pos);
						}
					}
					if recovered_skipped > 0 {
						let cur = parent_data.skipped.load(Ordering::Relaxed);
						parent_data
							.skipped
							.store(cur.saturating_sub(recovered_skipped), Ordering::Relaxed);
					}
				}
			}
			for tally in &inside {
				add_tally(&mut tallies, &tally.name, tally.ended, tally.failed);
			}
			parent_failed_kinds.extend(own_failed_kinds);
			if child_skipped > 0 {
				parent_data
					.skipped
					.fetch_add(child_skipped, Ordering::Relaxed);
			}
			if total_bytes > 0 {
				parent_data
					.transferred_bytes
					.fetch_add(total_bytes, Ordering::Relaxed);
			}
		}
		if !data.opened.load(Ordering::Relaxed) {
			return;
		}

		let mut page = self.page();
		let scope: Vec<_> = span.scope().from_root().collect();
		let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
		let (depth, _) = open(&mut page, &scope, true);
		let source = Source::Span(id);
		let col = page.column().unwrap_or(MAX_LABEL);
		let name = label.render_line(page.palette, page.palette.subtle, page.palette.muted, col);
		let again = last.as_ref() == Some(&source);

		let dur = data.entered.get().unwrap_or(&data.created).elapsed();
		let time = fmt_dur(dur);
		let mut text = if failed {
			page.paint(page.palette.error, &format!("\u{2717} failed after {time}"))
		} else if cancelled {
			if ran {
				page.paint(
					page.palette.muted,
					&format!("\u{2298} cancelled after {time}"),
				)
			} else {
				page.paint(page.palette.muted, "\u{2298} cancelled")
			}
		} else if !ran {
			page.paint(page.palette.muted, "\u{2298} skipped")
		} else {
			page.paint(page.palette.muted, &format!("done in {time}"))
		};
		text.push_str(&format_summary(
			&page,
			inside,
			child_skipped,
			total_bytes,
			dur,
		));

		let leaf_style = if failed {
			page.palette.error
		} else {
			page.palette.border
		};
		page.row(
			(!again).then_some(&name),
			None,
			depth,
			END,
			leaf_style,
			&text,
		);
		*last = None;
		let _ = self.writer.make_writer().write_all(page.out.as_bytes());
	}
}

fn plain_lines(text: &str) -> String {
	text.split('\n').map(plain).collect::<Vec<_>>().join("\n")
}

fn format_summary(
	page: &Page,
	mut inside: Vec<Tally>,
	skipped: usize,
	total_bytes: u64,
	dur: Duration,
) -> String {
	inside.retain(|t| t.ended > 1 || t.failed > 0);
	inside.sort_by_key(|t| std::cmp::Reverse(t.ended));
	let mut out = String::new();
	for tally in inside.iter().take(MAX_KINDS) {
		out.push_str(&page.paint(page.palette.border, " \u{00b7} "));
		out.push_str(&page.paint(page.palette.subtle, &format!("{} ", tally.name)));
		out.push_str(&page.paint(page.palette.muted, &tally.ended.to_string()));
		if tally.failed > 0 {
			out.push_str(&page.paint(page.palette.error, &format!(" ({} failed)", tally.failed)));
		}
	}
	if skipped > 0 {
		out.push_str(&page.paint(page.palette.border, " \u{00b7} "));
		out.push_str(&page.paint(page.palette.muted, &format!("{skipped} skipped")));
	}
	if total_bytes > 0 {
		out.push_str(&page.paint(page.palette.border, " \u{00b7} "));
		let label = if dur.as_millis() >= 50 {
			let bps = total_bytes as f64 / dur.as_secs_f64();
			format!("\u{2193} {} ({})", fmt_bytes(total_bytes), fmt_rate(bps))
		} else {
			format!("\u{2193} {}", fmt_bytes(total_bytes))
		};
		out.push_str(&page.paint(page.palette.info, &label));
	}
	out
}

fn fmt_bytes(b: u64) -> String {
	const KIB: f64 = 1024.0;
	const MIB: f64 = 1024.0 * 1024.0;
	const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
	let f = b as f64;
	if f >= GIB {
		format!("{:.1} GiB", f / GIB)
	} else if f >= MIB {
		format!("{:.1} MiB", f / MIB)
	} else if f >= KIB {
		format!("{:.0} KiB", f / KIB)
	} else {
		format!("{b} B")
	}
}

fn fmt_rate(bps: f64) -> String {
	const KIB: f64 = 1024.0;
	const MIB: f64 = 1024.0 * 1024.0;
	const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
	if bps >= GIB {
		format!("{:.1}G/s", bps / GIB)
	} else if bps >= MIB {
		let m = bps / MIB;
		if m >= 100.0 {
			format!("{:.0}M/s", m)
		} else {
			format!("{:.1}M/s", m)
		}
	} else {
		format!("{:.0}K/s", (bps / KIB).max(1.0))
	}
}

#[cfg(test)]
mod tests {
	use std::io;
	use std::sync::{Arc, Mutex};

	use goodlog_terminal::ColorMode;
	use goodlog_terminal::text::{plain, width};
	use tracing::{error, info, info_span, warn};
	use tracing_subscriber::layer::SubscriberExt as _;

	use super::TreeLayer;

	#[derive(Clone, Default)]
	struct Buf(Arc<Mutex<Vec<u8>>>);

	impl io::Write for Buf {
		fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
			self.0.lock().unwrap().extend_from_slice(buf);
			Ok(buf.len())
		}

		fn flush(&mut self) -> io::Result<()> {
			Ok(())
		}
	}

	impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buf {
		type Writer = Self;

		fn make_writer(&'a self) -> Self::Writer {
			self.clone()
		}
	}

	fn capture(mode: ColorMode, cols: Option<usize>, f: impl FnOnce()) -> String {
		let buf = Buf::default();
		let layer = TreeLayer::with_test_config(buf.clone(), mode, cols);
		let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer));
		f();
		String::from_utf8(buf.0.lock().unwrap().clone()).unwrap()
	}

	#[test]
	fn names_a_span_once_until_another_writes_and_keeps_levels() {
		let text = capture(ColorMode::None, Some(100), || {
			let host = info_span!("deploying", host = "prod-eu");
			let one = info_span!(parent: &host, "building", drv = "openssl-3.6.0", on = "b-01");
			let two = info_span!(parent: &host, "building", drv = "rustc-1.88.0");
			one.in_scope(|| info!("first"));
			one.in_scope(|| info!(size = 2, "second\nline"));
			two.in_scope(|| warn!("\x1b[31mcompiler warning\x1b[0m"));
			one.in_scope(|| error!("third"));
			drop((one, two));
		});
		assert!(!text.contains('\x1b'));
		let lines: Vec<&str> = text.lines().collect();
		assert!(
			lines[0].contains("deploying prod-eu \u{2502}     \u{256d}"),
			"{lines:?}"
		);
		assert!(
			lines[1]
				.contains("building openssl-3.6.0 \u{2502} INF \u{2502} \u{256d} first  on=b-01"),
			"{lines:?}"
		);
		// Second line from same span does NOT repeat the span name!
		assert!(
			!lines[2].contains("openssl-3.6.0")
				&& lines[2].contains("INF \u{2502} \u{2502} second  size=2"),
			"{lines:?}"
		);
		assert!(lines[3].contains("\u{2502} \u{2502} line"), "{lines:?}");
		// Context switch to `two` re-prints the left column.
		assert!(
			lines[4]
				.contains("building rustc-1.88.0 \u{2502} WRN \u{2502} \u{256d} compiler warning"),
			"{lines:?}"
		);
		// Switch back to `one` re-prints its name and marks ERR.
		assert!(
			lines[5].contains("building openssl-3.6.0 \u{2502} ERR \u{2502} \u{2502} third"),
			"{lines:?}"
		);
		// Closing `one` immediately after its own line omits repeated name and shows failure.
		assert!(
			!lines[6].contains("openssl-3.6.0")
				&& lines[6].contains("\u{2502} \u{2570} \u{2717} failed after"),
			"{lines:?}"
		);
		// Closing `host` includes the child tally (`building 2 (1 failed)`).
		assert!(
			lines.last().unwrap().contains("deploying prod-eu")
				&& lines.last().unwrap().contains("building 2 (1 failed)"),
			"{lines:?}"
		);
	}

	#[test]
	fn narrow_terminal_inlines_span_name_and_respects_width() {
		let text = capture(ColorMode::None, Some(56), || {
			let s = info_span!("building", drv = "openssl-3.6.0");
			s.in_scope(|| {
				info!(
					"Compiling 184 translation units with hardened flags and thin LTO profile enabled"
				);
				warn!("deprecated configure option");
			});
		});
		assert!(!text.contains('\x1b'));
		for line in text.lines() {
			assert!(width(line) <= 56, "overflowed 56 cols: {line:?}");
		}
		assert!(text.contains("INF \u{256d} building openssl-3.6.0 Compiling"));
		assert!(text.contains("WRN \u{2502} deprecated configure option"));
	}

	#[test]
	fn preserves_embedded_ansi_across_wrap_in_truecolor() {
		let text = capture(ColorMode::TrueColor, Some(52), || {
			let s = info_span!("building", drv = "openssl");
			s.in_scope(|| {
				warn!("\x1b[33mwarning:\x1b[0m \x1b[1mvariable `ctx` is unused across multiple lines of compiler output\x1b[0m");
			});
		});
		assert!(text.contains("\x1b[33m"));
		for line in text.lines() {
			assert!(width(&plain(line)) <= 52, "overflow: {:?}", plain(line));
		}
	}

	#[test]
	fn piped_mode_does_not_soft_wrap() {
		let text = capture(ColorMode::None, None, || {
			let long = "word ".repeat(40);
			info!(target: "fleet::deploy", "{long}");
		});
		assert_eq!(text.lines().count(), 1);
		assert!(text.contains("fleet::deploy \u{2502} INF"));
	}

	#[test]
	fn span_timer_starts_when_entered() {
		let text = capture(ColorMode::None, Some(100), || {
			let outer = info_span!("outer");
			std::thread::sleep(std::time::Duration::from_millis(250));
			info_span!(parent: &outer, "inner").in_scope(|| info!("started"));
			std::thread::sleep(std::time::Duration::from_millis(120));
		});
		// Outer waited 250ms before anything entered it, then ran ~120ms -> should be < 240ms!
		let last = text.lines().last().unwrap();
		assert!(last.contains("outer") && last.contains("done in"), "{last}");
	}

	#[cfg(feature = "progress")]
	#[test]
	fn closing_summary_includes_anti_double_counted_transferred_bytes() {
		use goodlog_progress::{ProgressLayer, SpanExt as _};

		let buf = Buf::default();
		let layer = TreeLayer::with_test_config(buf.clone(), ColorMode::None, Some(120));
		let reg = tracing_subscriber::registry()
			.with(layer)
			.with(ProgressLayer::new());
		let _guard = tracing::subscriber::set_default(reg);

		{
			let deploy = info_span!("deploying", host = "prod");
			deploy.in_scope(|| info!("start"));
			let copy = info_span!(parent: &deploy, "copying", from = "cache", unit = "bytes");
			let a = info_span!(parent: &copy, "transferring", name = "a", unit = "bytes");
			let b = info_span!(parent: &copy, "transferring", name = "b", unit = "bytes");
			a.pb_set_position(10 * 1024 * 1024);
			b.pb_set_position(20 * 1024 * 1024);
			// Umbrella reports the combined 30 MiB too — must NOT be double-counted as 60 MiB!
			copy.pb_set_position(30 * 1024 * 1024);
			drop((a, b, copy));
		}

		let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
		let last = text.lines().last().unwrap();
		assert!(
			text.contains("deploying prod")
				&& last.contains("transferring 2")
				&& last.contains("\u{2193} 30.0 MiB"),
			"expected anti-double-counted 30.0 MiB in closing summary, got:\n{text}"
		);
	}

	#[test]
	fn unstarted_and_cancelled_spans_report_skipped_not_done() {
		let text = capture(ColorMode::None, Some(120), || {
			let deploy = info_span!("deploying", host = "db-1");
			deploy.in_scope(|| info!("start"));
			// Closed without ever being entered -> skipped, not counted as done.
			let unstarted = info_span!(parent: &deploy, "activating", host = "db-1");
			drop(unstarted);
			// Entered and logged, then cancelled -> closes with cancelled, counts as skipped.
			let job = info_span!(
				parent: &deploy,
				"building",
				drv = "foo",
				cancelled = tracing::field::Empty
			);
			job.in_scope(|| {
				info!("working");
				job.record("cancelled", true);
			});
			drop(job);
		});
		assert!(
			text.contains("\u{2298} cancelled after"),
			"expected cancelled close line, got:\n{text}"
		);
		let last = text.lines().last().unwrap();
		assert!(
			last.contains("2 skipped")
				&& !last.contains("activating")
				&& !last.contains("building"),
			"expected 2 skipped in parent summary without counting them as done, got:\n{text}"
		);
	}

	#[test]
	fn nested_failures_count_innermost_only_and_retry_clears_failure_and_skipped_in_summary() {
		let text = capture(ColorMode::None, Some(140), || {
			let deploy = info_span!("deploying", host = "db-1");
			deploy.in_scope(|| info!("start"));
			// Attempt 1: outer copying + inner transferring fail, sibling cancelled.
			{
				let copy1 = info_span!(
					parent: &deploy,
					"copying",
					what = "inputs",
					error = "copy failed"
				);
				let tx1 = info_span!(
					parent: &copy1,
					"transferring",
					name = "glibc-2.42",
					error = "refused"
				);
				let tx_sib = info_span!(
					parent: &copy1,
					"transferring",
					name = "openssl.tar.gz",
					cancelled = true
				);
				tx1.in_scope(|| ());
				drop(tx1);
				tx_sib.in_scope(|| ());
				drop(tx_sib);
				drop(copy1);
			}
			// Attempt 2 under the exact same parent (`deploy`) succeeds -> clears failed & skipped!
			{
				let copy2 = info_span!(parent: &deploy, "copying", what = "inputs");
				let tx2 = info_span!(parent: &copy2, "transferring", name = "glibc-2.42");
				let tx2_sib = info_span!(parent: &copy2, "transferring", name = "openssl.tar.gz");
				tx2.in_scope(|| ());
				tx2_sib.in_scope(|| ());
				drop(tx2);
				drop(tx2_sib);
				drop(copy2);
			}
		});
		let last = text.lines().last().unwrap();
		assert!(
			!last.contains("failed") && !last.contains("skipped"),
			"recovered retry should clear both failed and skipped in closing summary:\n{text}"
		);
	}

	#[test]
	fn success_in_sibling_job_does_not_clear_real_failure_in_summary() {
		let text = capture(ColorMode::None, Some(140), || {
			let fleet = info_span!("fleet", env = "prod");
			fleet.in_scope(|| info!("start"));
			{
				let web = info_span!(parent: &fleet, "deploying", host = "web-1");
				let ssl = info_span!(
					parent: &web,
					"building",
					drv = "openssl-3.6.0",
					error = "exit code 2"
				);
				ssl.in_scope(|| ());
				drop(ssl);
				drop(web);
			}
			{
				let db = info_span!(parent: &fleet, "deploying", host = "db-1");
				let ssl = info_span!(parent: &db, "building", drv = "openssl-3.6.0");
				ssl.in_scope(|| ());
				drop(ssl);
				drop(db);
			}
		});
		let last = text.lines().last().unwrap();
		assert!(
			last.contains("building 2 (1 failed)"),
			"real failure in web-1 must remain in fleet summary even after db-1 succeeds:\n{text}"
		);
	}
}
