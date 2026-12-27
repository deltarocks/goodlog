//! Shows a live `nom`-style tree of open tracing spans, dependency chains, progress bars,
//! transfer rates and session counters through [`goodlog_terminal`].
//!
//! Built generically from standard tracing spans and fields:
//!
//! * The span name is the kind of work; the first non-numeric field identifies each item (stripping
//!   `/nix/store/<hash>-...drv` when present).
//! * `dependent.follows_from(&dependency)` places dependencies below what waits for them. A span
//!   shown via [`SpanExt::pb_start`] stays in a waiting state (clock paused) until it is entered.
//!   Shared dependencies appear once with `also for …`.
//! * Optional `needed_by` / `dep_of` string fields act as a fallback dependency link when a
//!   caller does not hold a `Span` handle to the dependent; `chain` renders an inline breadcrumb.
//! * An `ERROR` event inside a span, or a non-empty `error` field, turns it red (keeping its live
//!   bar until it closes) and pins it in the tree until the session ends.
//! * `unit = "bytes"` renders remaining size, total size and live throughput with no bar. All
//!   other spans with a length render a bar without a percent number (showing `pos/len` only for
//!   small countable totals `<= 99`).

use std::any::TypeId;
use std::fmt::Debug;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::Thread;
use std::time::{Duration, Instant};

use goodlog_terminal::label::{Label, TransferredBytes};
use goodlog_terminal::style::Palette;
use goodlog_terminal::text::plain;
use goodlog_terminal::{Attached, ColorMode, Line, Live, Place, Size, attach, color_mode, repaint};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Span, Subscriber};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::LookupSpan;

mod view;

const REDRAW: Duration = Duration::from_millis(90);
const LINGER: Duration = Duration::from_millis(800);
const RATE_EVERY: Duration = Duration::from_millis(400);

struct Bar {
	key: u64,
	/// Cleared when the span closes, since tracing reuses span IDs.
	id: Option<Id>,
	parent: Option<u64>,
	needed_by: Vec<u64>,
	waits_for: Vec<u64>,
	shown: bool,
	entered: bool,
	failed: bool,
	cancelled: bool,
	dep_failed: bool,
	has_failed_child: bool,
	counted_failure: bool,
	/// `(span_name, value)` of skipped/cancelled child spans counted under this bar, so a
	/// succeeding retry of this bar (or of a matching sibling under the same parent) can clear
	/// those skipped counts even after the skipped rows have aged out.
	skipped_under: Vec<(String, String)>,
	label: Label,
	message: String,
	length: Option<u64>,
	position: u64,
	has_byte_child: bool,
	counted_bytes: u64,
	shared_bytes: Arc<TransferredBytes>,
	speed: Speed,
	started: Instant,
	ended: Option<Instant>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum State {
	Failed,
	Running,
	Waiting,
	Skipped,
	Done,
}

impl Bar {
	fn state(&self) -> State {
		if self.failed {
			State::Failed
		} else if self.cancelled {
			State::Skipped
		} else if self.ended.is_some() {
			if self.entered {
				State::Done
			} else {
				State::Skipped
			}
		} else if !self.entered {
			// A failed dependency is provisional while this span is still open: it stays in
			// Waiting (rendered as "blocked" when no live deps remain) and only becomes Skipped if
			// it closes without starting. Starting clears `dep_failed` on this span and above it.
			State::Waiting
		} else {
			State::Running
		}
	}

	fn elapsed(&self) -> Duration {
		self.ended
			.unwrap_or_else(Instant::now)
			.saturating_duration_since(self.started)
	}

	fn is_upload(&self) -> bool {
		let lower = self.label.name().to_ascii_lowercase();
		lower.contains("upload") || lower.contains("push")
	}

	fn is_transfer(&self) -> bool {
		if self.label.explicit_bytes() || self.label.has_transfer_fields() {
			return true;
		}
		is_transfer_verb(self.label.name())
	}

	/// Byte-scale size and rate display is enabled only by explicit `unit = "bytes"` (or `"B"`).
	/// Spans without `unit = "bytes"` always render as unitless counts/bars, even if their name
	/// or fields look like a transfer.
	fn is_bytes(&self) -> bool {
		self.label.explicit_bytes()
	}
}

fn is_transfer_verb(name: &str) -> bool {
	let lower = name.to_ascii_lowercase();
	[
		"copy",
		"download",
		"upload",
		"fetch",
		"substitut",
		"transfer",
		"sync",
		"pull",
		"push",
	]
	.iter()
	.any(|kw| lower.contains(kw))
}

struct Speed {
	at: Instant,
	moved: u64,
	rate: f64,
}

impl Speed {
	fn new() -> Self {
		Self {
			at: Instant::now(),
			moved: 0,
			rate: 0.0,
		}
	}

	fn sample(&mut self, moved: u64) {
		let passed = self.at.elapsed();
		if passed < RATE_EVERY {
			return;
		}
		let now = moved.saturating_sub(self.moved) as f64 / passed.as_secs_f64();
		self.rate = if self.rate == 0.0 {
			now
		} else {
			self.rate * 0.6 + now * 0.4
		};
		self.at = Instant::now();
		self.moved = moved;
	}
}

/// Aggregated statistics for spans sharing one name (kind of work).
struct Kind {
	name: String,
	done: usize,
	failed: usize,
	skipped: usize,
	moved: u64,
	speed: Speed,
	is_bytes: bool,
}

#[derive(Default)]
struct Bars {
	list: Vec<Bar>,
	kinds: Vec<Kind>,
	next: u64,
	since: Option<Instant>,
	widths: view::Widths,
}

impl Bars {
	fn find(&mut self, id: &Id) -> Option<&mut Bar> {
		self.list.iter_mut().find(|bar| bar.id.as_ref() == Some(id))
	}

	fn kind(&mut self, name: &str) -> &mut Kind {
		let at = self.kinds.iter().position(|kind| kind.name == name);
		let at = at.unwrap_or_else(|| {
			self.kinds.push(Kind {
				name: name.to_owned(),
				done: 0,
				failed: 0,
				skipped: 0,
				moved: 0,
				speed: Speed::new(),
				is_bytes: false,
			});
			self.kinds.len() - 1
		});
		&mut self.kinds[at]
	}

	fn note_umbrella_bytes(&mut self, child_key: u64) {
		let Some(child) = self.list.iter().find(|b| b.key == child_key) else {
			return;
		};
		if !child.is_bytes() {
			return;
		}
		let mut next = child.parent;
		while let Some(pkey) = next {
			let Some(pos) = self.list.iter().position(|b| b.key == pkey) else {
				break;
			};
			let parent_next = self.list[pos].parent;
			if self.list[pos].is_bytes() && !self.list[pos].has_byte_child {
				self.list[pos].has_byte_child = true;
				let prev = std::mem::take(&mut self.list[pos].counted_bytes);
				self.list[pos].shared_bytes.store(0);
				if prev > 0 {
					let pname = self.list[pos].label.name().to_owned();
					let kind = self.kind(&pname);
					kind.moved = kind.moved.saturating_sub(prev);
				}
			}
			next = parent_next;
		}
	}

	fn move_to(&mut self, id: &Id, to: impl FnOnce(u64) -> u64) {
		let Some(pos) = self.list.iter().position(|b| b.id.as_ref() == Some(id)) else {
			return;
		};
		let before = self.list[pos].position;
		self.list[pos].position = to(before);
		let moved = self.list[pos].position.saturating_sub(before);
		let key = self.list[pos].key;
		if moved > 0 && !self.list[pos].entered {
			self.list[pos].entered = true;
			self.list[pos].started = Instant::now();
			self.clear_dep_failed(key);
		}
		let is_bytes = self.list[pos].is_bytes();
		if is_bytes {
			self.note_umbrella_bytes(key);
			let Some(pos) = self.list.iter().position(|b| b.key == key) else {
				return;
			};
			if !self.list[pos].has_byte_child {
				self.list[pos].counted_bytes = self.list[pos].counted_bytes.saturating_add(moved);
				let total = self.list[pos].counted_bytes;
				self.list[pos].shared_bytes.store(total);
				let name = self.list[pos].label.name().to_owned();
				let kind = self.kind(&name);
				kind.is_bytes = true;
				kind.moved = kind.moved.saturating_add(moved);
			}
		}
	}

	fn remove(&mut self, key: u64) {
		let Some(at) = self.list.iter().position(|bar| bar.key == key) else {
			return;
		};
		let gone = self.list.remove(at);
		for bar in &mut self.list {
			if bar.parent == Some(key) {
				bar.parent = gone.parent;
			}
		}
	}

	fn mark_dependents_blocked(&mut self, root_key: u64) {
		let mut queue = vec![root_key];
		while let Some(failed_key) = queue.pop() {
			let mut next = Vec::new();
			for bar in &mut self.list {
				if bar.ended.is_none() && bar.waits_for.contains(&failed_key) && !bar.dep_failed {
					bar.dep_failed = true;
					next.push(bar.key);
				}
			}
			queue.extend(next);
		}
	}

	/// Clears provisional `dep_failed` on `root_key` and transitively on any open dependents
	/// waiting on it (e.g. when a fallback build starts after an earlier shared run failed).
	fn clear_dep_failed(&mut self, root_key: u64) {
		let mut queue = vec![root_key];
		if let Some(bar) = self.list.iter_mut().find(|b| b.key == root_key) {
			bar.dep_failed = false;
		}
		while let Some(active_key) = queue.pop() {
			let mut next = Vec::new();
			for bar in &mut self.list {
				if bar.ended.is_none() && bar.waits_for.contains(&active_key) && bar.dep_failed {
					bar.dep_failed = false;
					next.push(bar.key);
				}
			}
			queue.extend(next);
		}
	}

	/// Marks enclosing tracing parents and direct `follows_from` / `needed_by` dependents so they
	/// do not double-count a failure that their inner span already counted.
	fn mark_failed_ancestors(
		&mut self,
		parent: Option<u64>,
		needed_by: &[u64],
		dep_link: Option<&str>,
	) {
		let mut next = parent;
		while let Some(pkey) = next {
			let Some(pos) = self.list.iter().position(|b| b.key == pkey) else {
				break;
			};
			self.list[pos].has_failed_child = true;
			next = self.list[pos].parent;
		}
		for &dep_key in needed_by {
			if let Some(bar) = self.list.iter_mut().find(|b| b.key == dep_key) {
				bar.has_failed_child = true;
			}
		}
		if let Some(target) = dep_link {
			for bar in &mut self.list {
				if bar.ended.is_none() && bar.label.own() == target {
					bar.has_failed_child = true;
				}
			}
		}
	}

	/// Drops previously failed attempt(s) of the same work within the same job (same parent span,
	/// or explicit `attempt` at top level) when a retry succeeds, clearing their failure counts,
	/// any skipped/cancelled siblings under those failed attempts, and any matching skipped
	/// sibling directly under the same parent. Never matches across different parent spans/hosts.
	fn recover_retry(&mut self, parent: Option<u64>, name: &str, value: &str, has_attempt: bool) {
		if (value.is_empty() && !has_attempt) || (parent.is_none() && !has_attempt) {
			return;
		}

		// 1. Recover matching failed attempt(s) with the exact same parent span.
		let mut to_recover: Vec<u64> = self
			.list
			.iter()
			.filter(|b| {
				b.failed
					&& b.ended.is_some()
					&& b.parent == parent
					&& b.label.name() == name
					&& b.label.value() == value
			})
			.map(|b| b.key)
			.collect();

		// Walk all closed descendants pinned/lingering underneath the recovered failed attempt(s).
		let mut idx = 0;
		while idx < to_recover.len() {
			let pkey = to_recover[idx];
			idx += 1;
			for bar in &self.list {
				if bar.ended.is_some() && bar.parent == Some(pkey) && !to_recover.contains(&bar.key)
				{
					to_recover.push(bar.key);
				}
			}
		}

		let mut recovered_skipped_kinds: Vec<String> = Vec::new();
		for key in to_recover {
			let Some(pos) = self.list.iter().position(|b| b.key == key) else {
				continue;
			};
			let counted_fail = self.list[pos].counted_failure;
			let kind_name = self.list[pos].label.name().to_owned();
			let skipped_under = std::mem::take(&mut self.list[pos].skipped_under);
			for (sk_kind, _) in skipped_under {
				recovered_skipped_kinds.push(sk_kind);
			}
			self.remove(key);
			if counted_fail {
				let kind = self.kind(&kind_name);
				kind.failed = kind.failed.saturating_sub(1);
			}
		}

		// 2. Also recover any matching skipped/cancelled sibling directly under the same parent.
		if let Some(pkey) = parent {
			if let Some(pbar) = self.list.iter_mut().find(|b| b.key == pkey) {
				let before = pbar.skipped_under.len();
				pbar.skipped_under
					.retain(|(k, v)| !(k == name && v == value));
				let cleared = before - pbar.skipped_under.len();
				for _ in 0..cleared {
					recovered_skipped_kinds.push(name.to_owned());
				}
			}
			let lingering_skipped: Vec<u64> =
				self.list
					.iter()
					.filter(|b| {
						!b.failed
							&& b.ended.is_some() && b.state() == State::Skipped
							&& b.parent == Some(pkey)
							&& b.label.name() == name
							&& b.label.value() == value
					})
					.map(|b| b.key)
					.collect();
			for key in lingering_skipped {
				self.remove(key);
			}
		}

		for sk_kind in recovered_skipped_kinds {
			let kind = self.kind(&sk_kind);
			kind.skipped = kind.skipped.saturating_sub(1);
		}

		// Refresh `has_failed_child` on open spans if all their failed children were recovered.
		let remaining_failed_parents: Vec<Option<u64>> = self
			.list
			.iter()
			.filter(|b| b.failed)
			.map(|b| b.parent)
			.collect();
		for bar in &mut self.list {
			if bar.ended.is_none()
				&& bar.has_failed_child
				&& !remaining_failed_parents.contains(&Some(bar.key))
			{
				bar.has_failed_child = false;
			}
		}
	}

	fn end(&mut self, id: &Id) {
		let Some(pos) = self.list.iter().position(|b| b.id.as_ref() == Some(id)) else {
			return;
		};
		self.list[pos].id = None;
		self.list[pos].ended = Some(Instant::now());
		let key = self.list[pos].key;
		let parent = self.list[pos].parent;
		let needed_by = self.list[pos].needed_by.clone();
		let dep_link = self.list[pos].label.dep_link().map(ToOwned::to_owned);
		let entered = self.list[pos].entered;
		let failed = self.list[pos].failed;
		let cancelled = self.list[pos].cancelled;
		let dep_failed = self.list[pos].dep_failed;
		let has_failed_child = self.list[pos].has_failed_child;
		let skipped = !failed && (cancelled || !entered);
		let track_skipped = self.list[pos].shown
			|| self.list[pos].parent.is_some()
			|| dep_failed
			|| cancelled
			|| !self.list[pos].waits_for.is_empty();
		if skipped && track_skipped {
			self.list[pos].shown = true;
		}
		let shown = self.list[pos].shown;
		let name = self.list[pos].label.name().to_owned();
		let value = self.list[pos].label.value().to_owned();
		let has_attempt = self.list[pos].label.has_attempt();

		if failed {
			let count_this = shown && !has_failed_child;
			self.list[pos].counted_failure = count_this;
			self.mark_failed_ancestors(parent, &needed_by, dep_link.as_deref());
		}
		// Only propagate provisional blocked state from real failure, cancellation, or an already
		// failed dependency chain — never when an unstarted span closes cleanly (e.g. work was
		// already satisfied elsewhere).
		if failed || cancelled || dep_failed {
			self.mark_dependents_blocked(key);
		}
		for bar in &mut self.list {
			bar.needed_by.retain(|other| *other != key);
			bar.waits_for.retain(|other| *other != key);
		}
		if !shown {
			self.remove(key);
			return;
		}
		if failed {
			if !has_failed_child {
				self.kind(&name).failed += 1;
			}
		} else if skipped {
			self.kind(&name).skipped += 1;
			if let Some(pkey) = parent
				&& let Some(pbar) = self.list.iter_mut().find(|b| b.key == pkey)
			{
				pbar.skipped_under.push((name.clone(), value.clone()));
			}
		} else {
			self.kind(&name).done += 1;
			self.recover_retry(parent, &name, &value, has_attempt);
		}
		if !self.open() {
			self.list.retain(|bar| bar.id.is_some());
			self.kinds.clear();
			self.since = None;
			self.widths = view::Widths::default();
		}
	}

	fn open(&self) -> bool {
		self.list.iter().any(|bar| bar.shown && bar.id.is_some())
	}

	/// Drops completed spans after `LINGER`, keeps failed spans pinned, and updates EMA speeds.
	fn age(&mut self) {
		let old: Vec<u64> = self
			.list
			.iter()
			.filter(|bar| !bar.failed && bar.ended.is_some_and(|ended| ended.elapsed() > LINGER))
			.map(|bar| bar.key)
			.collect();
		for key in old {
			self.remove(key);
		}
		for bar in &mut self.list {
			bar.speed.sample(bar.position);
		}
		for kind in &mut self.kinds {
			kind.speed.sample(kind.moved);
		}
	}
}

struct Shared {
	bars: Mutex<Bars>,
	palette: Palette,
	clock: Instant,
	redraw: Thread,
}

impl Shared {
	fn bars(&self) -> MutexGuard<'_, Bars> {
		self.bars.lock().unwrap_or_else(|e| e.into_inner())
	}

	fn change(&self, id: &Id, change: impl FnOnce(&mut Bar)) {
		if let Some(bar) = self.bars().find(id) {
			change(bar);
		}
	}

	fn show(&self, id: &Id, enter: bool) {
		let mut bars = self.bars();
		let Some(bar) = bars.find(id) else { return };
		let (key, shown) = (bar.key, bar.shown);
		let mut entered_keys = Vec::new();
		let mut next = enter.then_some(key);
		while let Some(key) = next {
			let Some(bar) = bars.list.iter_mut().find(|bar| bar.key == key) else {
				break;
			};
			next = if bar.entered { None } else { bar.parent };
			if !bar.entered {
				bar.entered = true;
				bar.started = Instant::now();
				entered_keys.push(key);
			}
		}
		for entered_key in entered_keys {
			bars.clear_dep_failed(entered_key);
		}
		if shown {
			return;
		}
		let mut next = Some(key);
		while let Some(key) = next {
			let Some(bar) = bars.list.iter_mut().find(|bar| bar.key == key) else {
				break;
			};
			next = if bar.shown { None } else { bar.parent };
			bar.shown = true;
		}
		bars.since.get_or_insert_with(Instant::now);
		drop(bars);
		self.redraw.unpark();
	}
}

/// Shows a live `nom`-style tree of active spans, dependency chains, progress bars, transfer rates
/// and counters for every span that was entered or started, until it closes.
pub struct ProgressLayer {
	shared: Arc<Shared>,
	_attached: Attached,
}

impl ProgressLayer {
	#[allow(clippy::new_without_default)]
	pub fn new() -> Self {
		Self::with_mode(color_mode())
	}

	fn with_mode(mode: ColorMode) -> Self {
		let (give, take) = std::sync::mpsc::channel::<Arc<Shared>>();
		let redraw = std::thread::Builder::new()
			.name("goodlog-progress".to_owned())
			.spawn(move || {
				let Ok(shared) = take.recv() else { return };
				loop {
					if shared.bars().open() {
						repaint();
						std::thread::sleep(REDRAW);
					} else {
						std::thread::park();
					}
				}
			})
			.expect("threads can be started")
			.thread()
			.clone();
		let shared = Arc::new(Shared {
			bars: Mutex::default(),
			palette: Palette::for_mode(mode),
			clock: Instant::now(),
			redraw,
		});
		let _ = give.send(shared.clone());
		Self {
			_attached: attach(Place::Progress, shared.clone()),
			shared,
		}
	}
}

#[derive(Default)]
struct Fields(Vec<(String, String)>);

impl Visit for Fields {
	fn record_str(&mut self, field: &Field, value: &str) {
		self.0.push((field.name().to_owned(), value.to_owned()));
	}

	fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
		self.0.push((field.name().to_owned(), format!("{value:?}")));
	}
}

impl<S> Layer<S> for ProgressLayer
where
	S: Subscriber + for<'a> LookupSpan<'a>,
{
	fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
		let mut fields = Fields::default();
		attrs.record(&mut fields);
		let ancestors: Vec<Id> = ctx
			.span_scope(id)
			.map(|scope| scope.skip(1).map(|span| span.id()).collect())
			.unwrap_or_default();
		let shared_bytes = Arc::new(TransferredBytes::new());
		if let Some(span) = ctx.span(id) {
			span.extensions_mut().insert(shared_bytes.clone());
		}
		let mut bars = self.shared.bars();
		let parent = ancestors
			.iter()
			.find_map(|id| bars.find(id).map(|bar| bar.key));
		let key = bars.next;
		bars.next += 1;
		let label = Label::new(attrs.metadata().name(), fields.0);
		bars.list.push(Bar {
			key,
			id: Some(id.clone()),
			parent,
			needed_by: Vec::new(),
			waits_for: Vec::new(),
			shown: false,
			entered: false,
			failed: label.failed(),
			cancelled: label.cancelled(),
			dep_failed: false,
			has_failed_child: false,
			counted_failure: false,
			skipped_under: Vec::new(),
			label,
			message: String::new(),
			length: None,
			position: 0,
			has_byte_child: false,
			counted_bytes: 0,
			shared_bytes,
			speed: Speed::new(),
			started: Instant::now(),
			ended: None,
		});
		bars.note_umbrella_bytes(key);
	}

	fn on_record(&self, id: &Id, values: &Record<'_>, _: Context<'_, S>) {
		let mut fields = Fields::default();
		values.record(&mut fields);
		if fields.0.is_empty() {
			return;
		}
		self.shared.change(id, |bar| {
			bar.label.record(fields.0);
			bar.failed |= bar.label.failed();
			bar.cancelled |= bar.label.cancelled();
		});
	}

	fn on_follows_from(&self, dependent: &Id, dependency: &Id, _: Context<'_, S>) {
		let mut bars = self.shared.bars();
		let Some(above) = bars.find(dependent).map(|bar| bar.key) else {
			return;
		};
		let Some(below) = bars.find(dependency).map(|bar| bar.key) else {
			return;
		};
		if above == below {
			return;
		}
		if let Some(bar) = bars.find(dependent)
			&& !bar.waits_for.contains(&below)
		{
			bar.waits_for.push(below);
		}
		// Reject cycles in the dependency graph.
		let mut next = Some(above);
		while let Some(key) = next {
			if key == below {
				return;
			}
			next = bars
				.list
				.iter()
				.find(|bar| bar.key == key)
				.and_then(|bar| bar.needed_by.first().copied().or(bar.parent));
		}
		if let Some(bar) = bars.find(dependency)
			&& !bar.needed_by.contains(&above)
		{
			bar.needed_by.push(above);
		}
	}

	fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
		if *event.metadata().level() == Level::ERROR
			&& let Some(span) = ctx.event_span(event)
		{
			self.shared.change(&span.id(), |bar| bar.failed = true);
		}
	}

	fn on_enter(&self, id: &Id, _: Context<'_, S>) {
		self.shared.show(id, true);
	}

	fn on_close(&self, id: Id, _: Context<'_, S>) {
		let mut bars = self.shared.bars();
		let was_open = bars.open();
		bars.end(&id);
		let was_last = was_open && !bars.open();
		drop(bars);
		if was_last {
			repaint();
		}
	}

	unsafe fn downcast_raw(&self, id: TypeId) -> Option<*const ()> {
		if id == TypeId::of::<Self>() {
			Some(std::ptr::from_ref(self).cast())
		} else if id == TypeId::of::<Shared>() {
			Some(Arc::as_ptr(&self.shared).cast())
		} else {
			None
		}
	}
}

impl Live for Shared {
	fn lines(&self, size: Size) -> Vec<Line> {
		let mut bars = self.bars();
		bars.age();
		view::render(&mut bars, size, self.palette, self.clock)
	}
}

/// Changes the bar of a span. Does nothing for a span without one.
pub trait SpanExt {
	/// Shows the bar before the span is entered (keeping it in a waiting state if it follows from
	/// open dependencies).
	fn pb_start(&self);
	fn pb_set_message(&self, message: &str);
	fn pb_set_length(&self, length: u64);
	fn pb_set_position(&self, position: u64);
	fn pb_inc(&self, by: u64);
}

fn change(span: &Span, change: impl FnOnce(&mut Bar)) {
	span.with_subscriber(|(id, dispatch)| {
		if let Some(shared) = dispatch.downcast_ref::<Shared>() {
			shared.change(id, change);
		}
	});
}

fn advance(span: &Span, to: impl FnOnce(u64) -> u64) {
	span.with_subscriber(|(id, dispatch)| {
		if let Some(shared) = dispatch.downcast_ref::<Shared>() {
			shared.bars().move_to(id, to);
		}
	});
}

impl SpanExt for Span {
	fn pb_start(&self) {
		self.with_subscriber(|(id, dispatch)| {
			if let Some(shared) = dispatch.downcast_ref::<Shared>() {
				shared.show(id, false);
			}
		});
	}

	fn pb_set_message(&self, message: &str) {
		change(self, |bar| bar.message = plain(message));
	}

	fn pb_set_length(&self, length: u64) {
		self.with_subscriber(|(id, dispatch)| {
			if let Some(shared) = dispatch.downcast_ref::<Shared>() {
				let mut bars = shared.bars();
				if let Some(bar) = bars.find(id) {
					bar.length = Some(length);
					let key = bar.key;
					bars.note_umbrella_bytes(key);
				}
			}
		});
	}

	fn pb_set_position(&self, position: u64) {
		advance(self, |_| position);
	}

	fn pb_inc(&self, by: u64) {
		advance(self, |position| position.saturating_add(by));
	}
}

#[cfg(test)]
mod tests {
	use std::sync::Arc;

	use goodlog_terminal::text::{plain, width};
	use goodlog_terminal::{ColorMode, Live as _, Size};
	use tracing::subscriber::{DefaultGuard, set_default};
	use tracing::{error, info_span};
	use tracing_subscriber::layer::SubscriberExt as _;

	use super::{ProgressLayer, Shared, SpanExt as _};

	fn start() -> (Arc<Shared>, DefaultGuard) {
		let layer = ProgressLayer::with_mode(ColorMode::None);
		let shared = layer.shared.clone();
		(
			shared,
			set_default(tracing_subscriber::registry().with(layer)),
		)
	}

	fn shown(shared: &Shared, cols: usize, rows: usize) -> Vec<String> {
		let lines = shared.lines(Size { cols, rows });
		assert!(
			lines.len() <= rows,
			"rows overflow: {} > {rows}",
			lines.len()
		);
		for line in &lines {
			let text = plain(line.styled());
			assert_eq!(line.width(), width(&text), "width mismatch on {text:?}");
			assert!(
				line.width() <= cols,
				"col overflow ({} > {cols}): {text:?}",
				line.width()
			);
		}
		lines
			.iter()
			.map(|line| plain(line.styled()).trim_end().to_owned())
			.collect()
	}

	#[test]
	fn follows_from_waiting_shared_deps_and_failures() {
		let (shared, _guard) = start();
		let deploy = info_span!("deploying", fleet = "prod");
		let lib = info_span!(parent: &deploy, "building", drv = "openssl-3.6.0", on = "build-01");
		let app1 = info_span!(parent: &deploy, "building", drv = "curl-8.17.0", on = "localhost");
		let app2 = info_span!(parent: &deploy, "building", drv = "nginx-1.29.4", on = "localhost");
		app1.follows_from(&lib);
		app2.follows_from(&lib);
		// Cycle attempt is safely ignored.
		lib.follows_from(&app1);

		app1.pb_start();
		app2.pb_start();
		lib.in_scope(|| ());
		lib.pb_set_length(2000);
		lib.pb_set_position(1500);
		lib.pb_set_message("buildPhase");

		let lines = shown(&shared, 100, 10);
		// Header + deploy + app1 + lib (once, with "also for nginx-1.29.4") + app2
		assert_eq!(lines.len(), 5, "{lines:#?}");
		assert!(
			lines[0].contains("building") && lines[0].contains("\u{25c7} 2"),
			"{}",
			lines[0]
		);
		// Waiting item shows waiting for 1 and NO elapsed clock at the end.
		assert!(
			lines[2].contains("curl-8.17.0")
				&& lines[2].contains("waiting for 1")
				&& !lines[2].ends_with('s'),
			"{}",
			lines[2]
		);
		// Shared dependency appears once under app1, annotates also for nginx, shows bar without %.
		assert!(
			lines[3].contains("openssl-3.6.0")
				&& lines[3].contains("also for nginx-1.29.4")
				&& lines[3].contains('\u{2501}')
				&& !lines[3].contains('%'),
			"{}",
			lines[3]
		);
		// An ERROR inside an open span keeps its live bar until it closes, then pins without a bar.
		lib.in_scope(|| error!("broken"));
		let mid = shown(&shared, 100, 10);
		assert!(
			mid.iter().any(|l| l.contains('\u{2717}')
				&& l.contains("openssl-3.6.0")
				&& l.contains('\u{2501}')),
			"open failed span should keep its bar:\n{mid:#?}"
		);
		drop(lib);
		let after = shown(&shared, 100, 10);
		assert!(
			after.iter().any(|l| l.contains('\u{2717}')
				&& l.contains("openssl-3.6.0")
				&& !l.contains('\u{2501}')),
			"{after:#?}"
		);
		assert!(after[0].contains("\u{2717} 1"), "{}", after[0]);
	}

	#[test]
	fn byte_formatting_requires_explicit_unit_bytes() {
		let (shared, _guard) = start();
		let copy_files = info_span!("copying", what = "files");
		let check_file = info_span!("checking", file = "flake.nix");
		let switch_hosts = info_span!("switching", from = "old", to = "new");
		let resync = info_span!("resyncing", cluster = "eu");
		let dl = info_span!("transferring", name = "glibc-2.42", unit = "bytes");

		let _g1 = copy_files.enter();
		copy_files.pb_set_length(200);
		copy_files.pb_set_position(40);

		let _g2 = check_file.enter();
		check_file.pb_set_length(500);
		check_file.pb_set_position(100);

		let _g3 = switch_hosts.enter();
		switch_hosts.pb_set_length(12);
		switch_hosts.pb_set_position(3);

		let _g4 = resync.enter();
		resync.pb_set_length(7);
		resync.pb_set_position(2);

		let _g5 = dl.enter();
		dl.pb_set_length(480_000_000);
		dl.pb_set_position(382_000_000);

		let lines = shown(&shared, 100, 10);
		for line in &lines[1..=4] {
			assert!(
				line.contains('\u{2501}') && !line.contains("left"),
				"non-byte span formatted as bytes: {line:?}"
			);
		}
		assert!(lines[3].contains("3/12"), "{}", lines[3]);
		assert!(lines[4].contains("2/7"), "{}", lines[4]);
		assert!(
			lines[5].contains("glibc-2.42")
				&& lines[5].contains("left of")
				&& !lines[5].contains('\u{2501}'),
			"{}",
			lines[5]
		);

		// Width safety across 1..200 cols and 1..8 rows
		for cols in 1..200 {
			for rows in 1..=6 {
				shown(&shared, cols, rows);
			}
		}
	}

	#[test]
	fn failed_dependency_leaves_dependents_skipped_not_done() {
		let (shared, _guard) = start();
		let deploy = info_span!("deploying", host = "db-1");
		let _deploy_g = deploy.enter();

		let upload = info_span!(parent: &deploy, "uploading", host = "db-1");
		let secrets = info_span!(parent: &deploy, "delivering secrets", host = "db-1");
		let activate = info_span!(parent: &deploy, "activating", host = "db-1");
		secrets.follows_from(&upload);
		activate.follows_from(&secrets);
		activate.pb_start();
		secrets.pb_start();
		upload.in_scope(|| error!("connection refused"));
		drop(upload);

		// While dependents are still open, dep failure is provisional (shown as waiting/blocked,
		// NOT prematurely skipped or counted in skipped).
		let while_open = shown(&shared, 100, 10);
		assert!(
			while_open[0].contains("\u{2717} 1 failed")
				&& !while_open[0].contains("skipped")
				&& !while_open[0].contains("done"),
			"status header wrong while dependents open:\n{while_open:#?}"
		);
		assert!(
			while_open
				.iter()
				.any(|l| l.contains("\u{25c7} delivering secrets") && l.contains("blocked")),
			"delivering secrets should show provisional blocked while open:\n{while_open:#?}"
		);
		assert!(
			while_open
				.iter()
				.any(|l| l.contains("\u{25c7} activating") && l.contains("waiting for 1")),
			"activating should stay waiting while delivering secrets is still open:\n{while_open:#?}"
		);

		// Dropping them without ever entering turns them into skipped, never ticked ✓ or done!
		drop(secrets);
		drop(activate);
		let after_drop = shown(&shared, 100, 10);
		assert!(
			after_drop[0].contains("\u{2717} 1 failed")
				&& after_drop[0].contains("\u{2298} 2 skipped")
				&& !after_drop[0].contains("done"),
			"status header wrong after dropping skipped dependents:\n{after_drop:#?}"
		);
		assert!(
			after_drop
				.iter()
				.any(|l| l.contains("\u{2298} activating") && !l.contains('\u{2713}')),
			"activating must not turn into checkmark after close:\n{after_drop:#?}"
		);
	}

	#[test]
	fn reversible_blocked_when_alternative_starts_after_dep_failure() {
		let (shared, _guard) = start();
		let web = info_span!("deploying", host = "web-1");
		let db = info_span!("deploying", host = "db-1");
		let _w = web.enter();
		let _d = db.enter();

		let web_ssl = info_span!(parent: &web, "building", drv = "openssl-3.6.0", on = "build-01");
		let db_ssl = info_span!(parent: &db, "building", drv = "openssl-3.6.0", on = "build-02");
		let pg = info_span!(parent: &db, "building", drv = "postgres-18.1", on = "build-02");
		let sys = info_span!(parent: &db, "building", drv = "db-1-system", on = "build-02");

		// db-1's openssl initially waits for web-1's openssl.
		db_ssl.follows_from(&web_ssl);
		pg.follows_from(&db_ssl);
		sys.follows_from(&pg);
		sys.pb_start();
		pg.pb_start();
		db_ssl.pb_start();
		web_ssl.in_scope(|| error!("exit code 2"));
		drop(web_ssl);

		// Before db-1 starts its own build, db_ssl is provisionally blocked (NOT skipped!).
		let before_fallback = shown(&shared, 110, 12);
		assert!(
			!before_fallback[0].contains("skipped")
				&& before_fallback
					.iter()
					.any(|l| l.contains("\u{25c7} building openssl-3.6.0") && l.contains("blocked")),
			"db_ssl should be provisionally blocked, not skipped:\n{before_fallback:#?}"
		);

		// db-1 builds openssl itself -> db_ssl runs, and pg + sys return to waiting (never skipped)!
		db_ssl.in_scope(|| ());
		let during_fallback = shown(&shared, 110, 12);
		assert!(
			!during_fallback.iter().any(|l| l.contains("skipped")),
			"no row should say skipped once db_ssl started:\n{during_fallback:#?}"
		);
		assert!(
			during_fallback
				.iter()
				.any(|l| l.contains("\u{25c7} building postgres-18.1")
					&& l.contains("waiting for 1")),
			"postgres should be waiting on db_ssl:\n{during_fallback:#?}"
		);
		assert!(
			during_fallback
				.iter()
				.any(|l| l.contains("\u{25c7} building db-1-system") && l.contains("waiting for 1")),
			"db-1-system should be waiting on postgres:\n{during_fallback:#?}"
		);

		// When db-1's openssl succeeds, web-1's real failure MUST stay red and counted (`✗ 1 failed`)
		// because web-1 and db-1 are different jobs (different parent spans)!
		drop(db_ssl);
		let after_db_done = shown(&shared, 110, 12);
		assert!(
			after_db_done[0].contains("\u{2717} 1 failed"),
			"web-1's real failure must stay counted when db-1 succeeds:\n{after_db_done:#?}"
		);
		assert!(
			after_db_done
				.iter()
				.any(|l| l.contains("\u{2717} building openssl-3.6.0")),
			"web-1's red row must stay pinned when db-1 succeeds:\n{after_db_done:#?}"
		);
	}

	#[test]
	fn two_jobs_same_subject_keeps_real_failure_red_and_counted() {
		let (shared, _guard) = start();
		let fleet = info_span!("fleet", env = "prod");
		let _f = fleet.enter();
		let web = info_span!(parent: &fleet, "deploying", host = "web-1");
		let db = info_span!(parent: &fleet, "deploying", host = "db-1");
		let _w = web.enter();
		let _d = db.enter();

		// web-1 fails openssl for good.
		let web_ssl = info_span!(
			parent: &web,
			"building",
			drv = "openssl-3.6.0",
			error = "builder failed"
		);
		web_ssl.in_scope(|| ());
		drop(web_ssl);

		// db-1 builds the same openssl under its own parent span and succeeds.
		let db_ssl = info_span!(parent: &db, "building", drv = "openssl-3.6.0");
		db_ssl.in_scope(|| ());
		drop(db_ssl);

		let lines = shown(&shared, 110, 12);
		assert!(
			lines[0].contains("\u{2717} 1 failed") && lines[0].contains("\u{2713} 1 done"),
			"real failure in web-1 must stay counted alongside db-1's success:\n{lines:#?}"
		);
		assert!(
			lines
				.iter()
				.any(|l| l.contains("\u{2717} building openssl-3.6.0")
					&& l.contains("builder failed")),
			"web-1's failed row must remain pinned and red:\n{lines:#?}"
		);
	}

	#[test]
	fn unstarted_clean_close_does_not_block_or_skip_dependents() {
		let (shared, _guard) = start();
		let deploy = info_span!("deploying", host = "web-1");
		let _g = deploy.enter();

		// A planned dependency closes unstarted with no error and no cancelled=true (e.g. another
		// job or cache already produced its output).
		let dep = info_span!(parent: &deploy, "building", drv = "zlib-1.3.1");
		let app = info_span!(parent: &deploy, "building", drv = "curl-8.17.0");
		app.follows_from(&dep);
		dep.pb_start();
		app.pb_start();
		drop(dep);

		// `dep` itself is skipped (never ticks ✓), but `app` MUST NOT become blocked or skipped!
		let after_dep = shown(&shared, 100, 10);
		assert!(
			after_dep
				.iter()
				.any(|l| l.contains("\u{2298} building zlib-1.3.1") && !l.contains('\u{2713}')),
			"unstarted dep itself should show skipped, not checkmark:\n{after_dep:#?}"
		);
		assert!(
			after_dep
				.iter()
				.any(|l| l.contains("\u{25c7} building curl-8.17.0")
					&& !l.contains("blocked")
					&& !l.contains("skipped")),
			"dependent of cleanly closed unstarted span must stay waiting, not blocked/skipped:\n{after_dep:#?}"
		);
		assert!(
			after_dep[0].contains("\u{2298} 1 skipped") && !after_dep[0].contains("2 skipped"),
			"only dep should count as skipped:\n{after_dep:#?}"
		);

		// `app` then runs and finishes normally as done.
		app.in_scope(|| ());
		drop(app);
		let after_app = shown(&shared, 100, 10);
		assert!(
			after_app[0].contains("\u{2713} 1 done") && after_app[0].contains("\u{2298} 1 skipped"),
			"app should finish as done:\n{after_app:#?}"
		);
	}

	#[test]
	fn long_error_with_store_paths_is_shortened_and_truncated_in_tree() {
		let (shared, _guard) = start();
		let deploy = info_span!("deploying", host = "demo");
		let _g = deploy.enter();
		let full_err = "store refused /nix/store/0123456789abcdef0123456789abcdef-openssl-3.6.0.tar.gz while copying to build-02: connection reset by peer after 30000ms timeout";
		let tx = info_span!(
			parent: &deploy,
			"transferring",
			name = "openssl-3.6.0.tar.gz",
			error = full_err
		);
		tx.in_scope(|| ());
		drop(tx);

		let lines = shown(&shared, 96, 8);
		let err_row = lines
			.iter()
			.find(|l| l.contains("\u{2717} transferring openssl-3.6.0.tar.gz"))
			.expect("failed row present");
		// Store hash stripped, reason shown (not dropped!) and shortened with ellipsis to fit.
		assert!(
			err_row.contains("store refused openssl-3.6.0.tar.gz")
				&& !err_row.contains("/nix/store/0123456789")
				&& err_row.contains('\u{2026}'),
			"expected shortened + ellipsized error reason in row:\n{err_row:?}"
		);
	}

	#[test]
	fn nested_failures_count_once_and_retry_recovery_clears_failure_and_cancelled_sibling() {
		let (shared, _guard) = start();
		let deploy = info_span!("deploying", host = "demo");
		let _g = deploy.enter();

		// 1. 4-level cascade with a cancelled sibling transfer inside the failed copy:
		//    building -> fetching inputs -> copying -> {transferring glibc (failed), transferring openssl (cancelled)}.
		// Must count as 1 failed (not 3) and 1 skipped.
		let build = info_span!(parent: &deploy, "building", drv = "openssl-3.6.0");
		let fetch1 = info_span!(parent: &build, "fetching inputs", drv = "openssl-3.6.0");
		let copy1 = info_span!(parent: &fetch1, "copying", what = "inputs of openssl-3.6.0");
		let tx1 =
			info_span!(parent: &copy1, "transferring", name = "glibc-2.42", error = "refused");
		let tx_sib = info_span!(
			parent: &copy1,
			"transferring",
			name = "openssl-3.6.0.tar.gz",
			cancelled = tracing::field::Empty
		);
		tx1.in_scope(|| ());
		drop(tx1);
		tx_sib.in_scope(|| tx_sib.record("cancelled", true));
		drop(tx_sib);
		copy1.in_scope(|| error!("copy failed"));
		drop(copy1);
		fetch1.in_scope(|| error!("fetch failed"));
		drop(fetch1);

		let after_fail = shown(&shared, 110, 12);
		assert!(
			after_fail[0].contains("\u{2717} 1 failed")
				&& after_fail[0].contains("\u{2298} 1 skipped"),
			"nested copy failure should count as 1 failed + 1 skipped:\n{after_fail:#?}"
		);

		// Simulate the cancelled sibling aging out past LINGER before the retry completes.
		{
			let mut bars = shared.bars();
			for bar in &mut bars.list {
				if bar.cancelled {
					bar.ended = Some(std::time::Instant::now() - std::time::Duration::from_secs(5));
				}
			}
		}
		let _ = shown(&shared, 110, 12);

		// 2. Retry succeeds under the exact same parent (`build`) -> clears BOTH failure AND
		//    the earlier cancelled sibling's skipped count, and unpins the failed rows!
		let fetch2 =
			info_span!(parent: &build, "fetching inputs", drv = "openssl-3.6.0", attempt = 2);
		let copy2 = info_span!(parent: &fetch2, "copying", what = "inputs of openssl-3.6.0");
		let tx2 = info_span!(parent: &copy2, "transferring", name = "glibc-2.42");
		let tx2_sib = info_span!(parent: &copy2, "transferring", name = "openssl-3.6.0.tar.gz");
		tx2.in_scope(|| ());
		tx2_sib.in_scope(|| ());
		drop(tx2);
		drop(tx2_sib);
		drop(copy2);
		drop(fetch2);

		let after_retry = shown(&shared, 110, 12);
		assert!(
			!after_retry[0].contains("failed") && !after_retry[0].contains("skipped"),
			"successful retry under same parent should clear both failed and skipped counts:\n{after_retry:#?}"
		);
		assert!(
			!after_retry.iter().any(|l| l.contains('\u{2717}')),
			"recovered failed rows should be unpinned:\n{after_retry:#?}"
		);
	}

	#[test]
	fn span_closed_without_starting_or_cancelled_is_skipped_not_done() {
		let (shared, _guard) = start();
		let deploy = info_span!("deploying", host = "web-1");
		let _deploy_g = deploy.enter();

		// 1. Span started with pb_start() but closed without ever being entered.
		let started_only = info_span!(parent: &deploy, "activating", host = "web-1");
		started_only.pb_start();
		drop(started_only);

		// 2. Child span closed without ever being entered OR pb_start()ed.
		let untouched = info_span!(parent: &deploy, "reloading", service = "nginx");
		drop(untouched);

		// 3. Running span explicitly marked cancelled = true before closing.
		let running = info_span!(
			parent: &deploy,
			"building",
			drv = "openssl-3.6.0",
			cancelled = tracing::field::Empty
		);
		running.in_scope(|| {
			running.pb_set_length(200);
			running.pb_set_position(60);
			running.record("cancelled", true);
		});
		drop(running);

		let lines = shown(&shared, 100, 10);
		assert!(
			lines[0].contains("\u{2298} 3 skipped") && !lines[0].contains("done"),
			"none of the 3 spans should count as done:\n{lines:#?}"
		);
		assert!(
			lines.iter().any(|l| l.contains("\u{2298} activating")
				&& l.contains("skipped")
				&& !l.contains('\u{2713}')),
			"pb_start-only span should show skipped:\n{lines:#?}"
		);
		assert!(
			lines.iter().any(|l| l.contains("\u{2298} reloading")
				&& l.contains("skipped")
				&& !l.contains('\u{2713}')),
			"unstarted child span should show skipped:\n{lines:#?}"
		);
		assert!(
			lines
				.iter()
				.any(|l| l.contains("\u{2298} building openssl-3.6.0")
					&& l.contains("cancelled")
					&& !l.contains('\u{2713}')),
			"cancelled span should show cancelled without checkmark:\n{lines:#?}"
		);
	}
}
