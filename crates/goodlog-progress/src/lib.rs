//! Shows a progress bar for each open tracing span, through [`goodlog_terminal`].

use std::any::TypeId;
use std::fmt::{Debug, Write as _};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::Thread;
use std::time::{Duration, Instant};

use goodlog_terminal::text::{cut, plain, width};
use goodlog_terminal::{Attached, Line, Live, Place, Size, attach, repaint};
use human_repr::HumanCount as _;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Span, Subscriber};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::LookupSpan;

const REDRAW: Duration = Duration::from_millis(100);
const NAME_WIDTH: usize = 18;
const MAX_BARS: usize = 30;

const MAGENTA: &str = "35";
const BLUE: &str = "1;34";
const DIM: &str = "2";
const RED: &str = "31";
const YELLOW: &str = "33";
const PLAIN: &str = "0";

struct Bar {
	id: Id,
	depth: usize,
	shown: bool,
	name: &'static str,
	fields: String,
	message: String,
	length: Option<u64>,
	position: u64,
	started: Instant,
}

struct Shared {
	bars: Mutex<Vec<Bar>>,
	colors: bool,
	redraw: Thread,
}

impl Shared {
	fn bars(&self) -> MutexGuard<'_, Vec<Bar>> {
		self.bars.lock().unwrap_or_else(|e| e.into_inner())
	}

	fn change(&self, id: &Id, change: impl FnOnce(&mut Bar)) {
		if let Some(bar) = self.bars().iter_mut().find(|bar| bar.id == *id) {
			change(bar);
		}
	}

	fn show(&self, id: &Id) {
		let mut bars = self.bars();
		let Some(at) = bars.iter().position(|bar| bar.id == *id) else {
			return;
		};
		if bars[at].shown {
			return;
		}
		let mut depth = bars[at].depth + 1;
		for bar in bars[..=at].iter_mut().rev() {
			if bar.depth < depth {
				bar.shown = true;
				depth = bar.depth;
			}
		}
		drop(bars);
		self.redraw.unpark();
	}
}

/// Shows a bar for every span that was entered, until it closes. Which spans, is up to the filter
/// of the layer.
pub struct ProgressLayer {
	shared: Arc<Shared>,
	_attached: Attached,
}

impl ProgressLayer {
	#[allow(clippy::new_without_default)]
	pub fn new() -> Self {
		let (give, take) = std::sync::mpsc::channel::<Arc<Shared>>();
		let redraw = std::thread::Builder::new()
			.name("goodlog-progress".to_owned())
			.spawn(move || {
				let Ok(shared) = take.recv() else { return };
				loop {
					if shared.bars().iter().any(|bar| bar.shown) {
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
			colors: goodlog_terminal::colors(),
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
struct Fields(String);

impl Visit for Fields {
	fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
		let space = if self.0.is_empty() { "" } else { " " };
		let _ = write!(self.0, "{space}{}={value:?}", field.name());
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
		let mut bars = self.shared.bars();
		let parent = ancestors
			.iter()
			.find_map(|id| bars.iter().position(|bar| bar.id == *id));
		let (at, depth) = match parent {
			Some(parent) => {
				let depth = bars[parent].depth;
				let children = bars[parent + 1..]
					.iter()
					.take_while(|bar| bar.depth > depth)
					.count();
				(parent + 1 + children, depth + 1)
			}
			None => (bars.len(), 0),
		};
		bars.insert(
			at,
			Bar {
				id: id.clone(),
				depth,
				shown: false,
				name: attrs.metadata().name(),
				fields: plain(&fields.0),
				message: String::new(),
				length: None,
				position: 0,
				started: Instant::now(),
			},
		);
	}

	fn on_record(&self, id: &Id, values: &Record<'_>, _: Context<'_, S>) {
		let mut fields = Fields::default();
		values.record(&mut fields);
		self.shared.change(id, |bar| {
			if !bar.fields.is_empty() {
				bar.fields.push(' ');
			}
			bar.fields.push_str(&plain(&fields.0));
		});
	}

	fn on_enter(&self, id: &Id, _: Context<'_, S>) {
		self.shared.show(id);
	}

	fn on_close(&self, id: Id, _: Context<'_, S>) {
		let mut bars = self.shared.bars();
		let Some(at) = bars.iter().position(|bar| bar.id == id) else {
			return;
		};
		let was_last = bars.remove(at).shown && !bars.iter().any(|bar| bar.shown);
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
		let bars = self.bars();
		let count = bars.iter().filter(|bar| bar.shown).count();
		let max = size.rows.min(MAX_BARS);
		let fits = if count > max {
			max.saturating_sub(1)
		} else {
			count
		};
		let mut lines: Vec<Line> = bars
			.iter()
			.filter(|bar| bar.shown)
			.take(fits)
			.map(|bar| self.line(bar, size.cols))
			.collect();
		if count > fits {
			let mut line = Line::default();
			let more = format!("+{} more", count - fits);
			self.push(&mut line, DIM, &cut(&more, size.cols));
			lines.push(line);
		}
		lines
	}
}

impl Shared {
	fn push(&self, line: &mut Line, style: &str, text: &str) {
		if self.colors {
			line.push_styled(style, text);
		} else {
			line.push(text);
		}
	}

	fn line(&self, bar: &Bar, cols: usize) -> Line {
		let elapsed = bar.started.elapsed();
		let mut numbers = String::new();
		if let Some(length) = bar.length {
			let _ = write!(numbers, "{}", bar.position.human_count_bare());
			if bar.position <= length {
				let _ = write!(numbers, " / {}", length.human_count_bare());
			}
			numbers.push(' ');
		}
		numbers.push_str(&short(elapsed));

		let start = "  ".repeat(bar.depth.min(cols / 8)) + "> ";
		let name = format!("{:<NAME_WIDTH$}", bar.name);
		let left = cols.saturating_sub(width(&start) + width(&name) + width(&numbers) + 3);
		let fields = cut(&bar.fields, left * 2 / 3);
		let message = cut(&bar.message, left - width(&fields));
		let fill = " ".repeat(left - width(&fields) - width(&message));

		let mut line = Line::default();
		if cols < width(&start) + width(&name) + width(&numbers) + 3 {
			self.push(&mut line, BLUE, &cut(&(start + bar.name), cols));
			return line;
		}
		self.push(&mut line, MAGENTA, &start);
		self.push(&mut line, BLUE, &name);
		line.push(" ").push(&message).push(&fill).push(" ");
		self.push(&mut line, DIM, &fields);
		line.push(" ");
		let age = match elapsed.as_secs() {
			61.. => RED,
			31.. => YELLOW,
			_ => PLAIN,
		};
		self.push(&mut line, age, &numbers);
		line
	}
}

fn short(time: Duration) -> String {
	match time.as_secs() {
		seconds @ 0..60 => format!("{seconds}s"),
		seconds @ 60..3600 => format!("{}m{:02}s", seconds / 60, seconds % 60),
		seconds => format!("{}h{:02}m", seconds / 3600, seconds / 60 % 60),
	}
}

/// Changes the bar of a span. Does nothing for a span without one.
pub trait SpanExt {
	/// Shows the bar before the span is entered.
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

impl SpanExt for Span {
	fn pb_start(&self) {
		self.with_subscriber(|(id, dispatch)| {
			if let Some(shared) = dispatch.downcast_ref::<Shared>() {
				shared.show(id);
			}
		});
	}

	fn pb_set_message(&self, message: &str) {
		change(self, |bar| bar.message = plain(message));
	}

	fn pb_set_length(&self, length: u64) {
		change(self, |bar| bar.length = Some(length));
	}

	fn pb_set_position(&self, position: u64) {
		change(self, |bar| bar.position = position);
	}

	fn pb_inc(&self, by: u64) {
		change(self, |bar| bar.position = bar.position.saturating_add(by));
	}
}

#[cfg(test)]
mod tests {
	use goodlog_terminal::text::plain;
	use goodlog_terminal::{Live as _, Size};
	use tracing::info_span;
	use tracing_subscriber::layer::SubscriberExt as _;

	use super::{ProgressLayer, SpanExt as _};

	#[test]
	fn bars_follow_their_spans() {
		let layer = ProgressLayer::new();
		let shared = layer.shared.clone();
		let shown = |cols, rows| -> Vec<String> {
			let lines = shared.lines(Size { cols, rows });
			assert!(lines.iter().all(|line| line.width() <= cols));
			lines.iter().map(|line| plain(line.styled())).collect()
		};
		let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer));

		let first = info_span!("first", host = "a");
		let second = info_span!("second");
		assert!(shown(60, 9).is_empty());
		let child = info_span!(parent: &first, "child");
		let _in_second = second.enter();
		child.in_scope(|| ());
		child.pb_set_length(2000);
		child.pb_set_position(1500);
		child.pb_set_message("one\x1b[1m\ntwo");
		assert_eq!(
			shown(60, 9),
			[
				"> first                                          host=\"a\" 0s",
				"  > child              one two                  1.5k / 2k 0s",
				"> second                                                  0s",
			]
			.map(|line| line.to_owned())
		);
		assert_eq!(shown(60, 2)[1], "+2 more");
		for cols in 1..200 {
			shown(cols, 9);
		}
		drop(child);
		drop(first);
		assert_eq!(shown(60, 9).len(), 1);
	}
}
