use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use goodlog_terminal::label::shorten_store_paths;
use goodlog_terminal::style::Palette;
use goodlog_terminal::text::{ellipsis, width};
use goodlog_terminal::{Line, Size};
use unicode_box_drawing::bc;

use crate::{Bar, Bars, State};

const MAX_BARS: usize = 30;
/// Up to here discrete counts (`6/16`, `1/4`) are shown beside the bar; larger unitless lengths
/// show only the bar with no percent number.
const COUNTABLE: u64 = 99;
const VERTICAL: char = bc!(tb).char();
const HORIZONTAL: char = bc!(rl).char();
const CHILD: char = bc!(trb).char();
const LAST_CHILD: char = bc!(tr).char_round();
const FILLED: char = bc!(rrll).char();
const HALF_FILLED: char = bc!(ll).char();
const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// Monotonic label column width so columns don't jitter horizontally as items arrive/leave.
#[derive(Default)]
pub(crate) struct Widths {
	label: usize,
}

struct Row {
	at: usize,
	rails: String,
	clamped: bool,
	has_direct_children: bool,
	linked_to_dep: bool,
}

pub(crate) fn render(bars: &mut Bars, size: Size, p: Palette, clock: Instant) -> Vec<Line> {
	if size.rows == 0 || size.cols == 0 {
		return Vec::new();
	}
	let (all, virtual_links) = tree(bars);
	if all.is_empty() {
		return Vec::new();
	}

	let spinner = SPINNER[(clock.elapsed().as_millis() / 90) as usize % SPINNER.len()];
	let header = header_line(bars, &all, &virtual_links, spinner, size.cols, p);
	if size.rows == 1 {
		return vec![header];
	}

	let bar_budget = (size.rows - 1).min(MAX_BARS);
	let has_overflow = all.len() > bar_budget;
	let room = if has_overflow {
		bar_budget.saturating_sub(1)
	} else {
		bar_budget
	};

	let selected = select(bars, &all, room);
	let hidden: Vec<usize> = {
		let shown_set: HashSet<usize> = selected.iter().map(|(at, _)| *at).collect();
		all.iter()
			.map(|(at, _)| *at)
			.filter(|at| !shown_set.contains(at))
			.collect()
	};

	let rows = connect(bars, &all, &selected, &virtual_links, size.cols);

	let list = &bars.list;
	for row in &rows {
		let bar = &list[row.at];
		bars.widths.label = bars
			.widths
			.label
			.max(width(&row.rails) + 2 + bar.label.width());
	}

	let mut out = Vec::with_capacity(1 + rows.len() + usize::from(!hidden.is_empty()));
	out.push(header);
	for row in &rows {
		out.push(bar_line(
			list,
			row,
			bars.widths.label,
			spinner,
			size.cols,
			p,
		));
	}
	if !hidden.is_empty() {
		out.push(overflow_line(list, &hidden, size.cols, p));
	}
	out
}

/// Builds the DFS preorder tree of shown bars: `(bar_index, parent_bar_index)`.
///
/// Parenting precedence:
/// 1. First still-open dependent from `follows_from` (`bar.needed_by`).
/// 2. Generic string fallback `needed_by` / `dep_of` / `for` matching another open bar's value.
/// 3. Tracing span parent (`bar.parent`).
fn tree(bars: &Bars) -> (Vec<(usize, Option<usize>)>, HashSet<usize>) {
	let places: HashMap<u64, usize> = bars
		.list
		.iter()
		.enumerate()
		.filter(|(_, bar)| bar.shown)
		.map(|(at, bar)| (bar.key, at))
		.collect();

	let mut value_to_at: HashMap<&str, usize> = HashMap::new();
	for (at, bar) in bars.list.iter().enumerate().filter(|(_, bar)| bar.shown) {
		if !bar.label.value().is_empty() && bar.ended.is_none() {
			value_to_at.entry(bar.label.value()).or_insert(at);
		}
	}

	let mut parent_of: HashMap<usize, Option<usize>> = HashMap::new();
	let mut virtual_links: HashSet<usize> = HashSet::new();

	for (at, bar) in bars.list.iter().enumerate().filter(|(_, bar)| bar.shown) {
		let via_follows = bar
			.needed_by
			.iter()
			.find_map(|key| places.get(key).copied())
			.filter(|p| bars.list[*p].ended.is_none() && *p != at);
		if let Some(p) = via_follows {
			parent_of.insert(at, Some(p));
			continue;
		}
		let via_field = bar
			.label
			.dep_link()
			.and_then(|target| value_to_at.get(target).copied())
			.filter(|p| *p != at);
		if let Some(p) = via_field {
			parent_of.insert(at, Some(p));
			virtual_links.insert(at);
			continue;
		}
		let via_span = bar.parent.and_then(|key| places.get(&key).copied());
		parent_of.insert(at, via_span);
	}

	// Break any accidental cycle from string `needed_by` fallbacks.
	let keys: Vec<usize> = parent_of.keys().copied().collect();
	for start in keys {
		let mut cur = parent_of[&start];
		let mut hops = 0;
		while let Some(p) = cur {
			if p == start || hops > parent_of.len() {
				let fallback = bars.list[start]
					.parent
					.and_then(|key| places.get(&key).copied());
				parent_of.insert(start, fallback);
				virtual_links.remove(&start);
				break;
			}
			cur = parent_of.get(&p).copied().flatten();
			hops += 1;
		}
	}

	let mut below: HashMap<Option<usize>, Vec<usize>> = HashMap::new();
	for (at, _) in bars.list.iter().enumerate().filter(|(_, bar)| bar.shown) {
		below.entry(parent_of[&at]).or_default().push(at);
	}

	let mut out = Vec::new();
	let mut open: Vec<(usize, Option<usize>)> = Vec::new();
	let mut visit = |parent: Option<usize>, open: &mut Vec<(usize, Option<usize>)>| {
		let next = below.remove(&parent).unwrap_or_default();
		open.extend(next.into_iter().rev().map(|at| (at, parent)));
	};
	visit(None, &mut open);
	while let Some((at, parent)) = open.pop() {
		out.push((at, parent));
		visit(Some(at), &mut open);
	}
	(out, virtual_links)
}

/// Priority selection when rows run out: `Failed` -> `Running` -> `Waiting` -> `Done`,
/// always keeping every selected item's ancestor path so the dependency chain stays intact.
fn select(bars: &Bars, all: &[(usize, Option<usize>)], room: usize) -> Vec<(usize, Option<usize>)> {
	if all.len() <= room {
		return all.to_vec();
	}
	let parents: HashMap<usize, Option<usize>> = all.iter().copied().collect();
	let depth = |at: usize| std::iter::successors(parents[&at], |at| parents[at]).count();
	let mut order: Vec<usize> = all.iter().map(|(at, _)| *at).collect();
	order.sort_by_cached_key(|at| {
		let bar = &bars.list[*at];
		(bar.state(), depth(*at), bar.started)
	});
	let mut taken = HashSet::new();
	for at in order {
		let path: Vec<usize> = std::iter::successors(Some(at), |at| parents[at])
			.take_while(|at| !taken.contains(at))
			.collect();
		if taken.len() + path.len() <= room {
			taken.extend(path);
		}
	}
	all.iter()
		.filter(|(at, _)| taken.contains(at))
		.copied()
		.collect()
}

fn connect(
	bars: &Bars,
	all: &[(usize, Option<usize>)],
	rows: &[(usize, Option<usize>)],
	virtual_links: &HashSet<usize>,
	cols: usize,
) -> Vec<Row> {
	let max_depth = (cols / 9).clamp(2, 8);
	let mut last = HashMap::new();
	for (at, parent) in rows {
		last.insert(*parent, *at);
	}
	let mut direct_parents: HashSet<usize> = HashSet::new();
	for &(child_at, parent) in all {
		if let Some(p) = parent {
			let is_dep = bars.list[child_at].needed_by.contains(&bars.list[p].key)
				|| virtual_links.contains(&child_at);
			if !is_dep {
				direct_parents.insert(p);
			}
		}
	}

	let mut depth_of: HashMap<usize, usize> = HashMap::new();
	let mut started: HashMap<usize, String> = HashMap::new();
	let mut out = Vec::with_capacity(rows.len());

	for &(at, parent) in rows {
		let d = parent.map_or(0, |p| depth_of[&p] + 1);
		depth_of.insert(at, d);
		let is_last = last[&parent] == at;
		let clamped = d > max_depth;
		let (rails, below) = if d == 0 {
			(String::new(), String::new())
		} else if clamped {
			let base = parent.map_or("", |p| started[&p].as_str());
			(base.to_owned(), base.to_owned())
		} else {
			let base = parent.map_or("", |p| started[&p].as_str());
			if is_last {
				(
					format!("{base}{LAST_CHILD}{HORIZONTAL}"),
					format!("{base}  "),
				)
			} else {
				(
					format!("{base}{CHILD}{HORIZONTAL}"),
					format!("{base}{VERTICAL} "),
				)
			}
		};
		started.insert(at, below);
		debug_assert!(bars.list[at].shown);
		out.push(Row {
			at,
			rails,
			clamped,
			has_direct_children: direct_parents.contains(&at),
			linked_to_dep: virtual_links.contains(&at),
		});
	}
	out
}

/// Top summary divider between scrolling logs and the live progress tree.
/// Uses per-kind counts + inner-only transfer rate, with a compact narrow fallback that keeps
/// active counts, failures, and throughput visible even on narrow terminals.
fn header_line(
	bars: &Bars,
	all: &[(usize, Option<usize>)],
	virtual_links: &HashSet<usize>,
	spinner: char,
	cols: usize,
	p: Palette,
) -> Line {
	let mut active_by_kind: Vec<(&str, usize, usize, bool)> = Vec::new();
	let mut total_running = 0usize;
	let mut total_transfers = 0usize;
	let mut total_waiting = 0usize;
	let mut open_skipped = 0usize;

	let mut direct_parents: HashSet<usize> = HashSet::new();
	for &(child_at, parent) in all {
		if let Some(p) = parent {
			let is_dep = bars.list[child_at].needed_by.contains(&bars.list[p].key)
				|| virtual_links.contains(&child_at);
			if !is_dep {
				direct_parents.insert(p);
			}
		}
	}

	for &(at, _) in all {
		let bar = &bars.list[at];
		if bar.ended.is_some() {
			continue;
		}
		match bar.state() {
			State::Waiting => {
				total_waiting += 1;
				continue;
			}
			State::Skipped => {
				open_skipped += 1;
				continue;
			}
			State::Running | State::Failed => {
				let is_parent_container = direct_parents.contains(&at) && !bar.is_bytes();
				if is_parent_container {
					continue;
				}
				let is_byte = bar.is_bytes();
				if is_byte {
					if bar.has_byte_child {
						continue;
					}
					total_transfers += 1;
				} else {
					total_running += 1;
				}
				if let Some(entry) = active_by_kind
					.iter_mut()
					.find(|(n, ..)| *n == bar.label.name())
				{
					entry.1 += 1;
				} else {
					active_by_kind.push((bar.label.name(), 1, 0, is_byte));
				}
			}
			State::Done => {}
		}
	}

	// Inner-only aggregate transfer rate (never double-counts parent copy umbrellas).
	let total_bps: f64 = bars
		.kinds
		.iter()
		.filter(|k| k.is_bytes)
		.map(|k| k.speed.rate)
		.sum();

	let total_done: usize = bars.kinds.iter().map(|k| k.done).sum();
	let total_failed: usize = bars.kinds.iter().map(|k| k.failed).sum();
	let total_skipped: usize = bars.kinds.iter().map(|k| k.skipped).sum::<usize>() + open_skipped;

	let elapsed = bars.since.map_or(Duration::ZERO, |s| s.elapsed());
	let elapsed_str = short(elapsed);

	let mut line = Line::default();
	if cols < 22 {
		let compact = format!("{spinner} {} active", all.len());
		line.push_styled(p.accent, &ellipsis(&compact, cols));
		return line;
	}

	line.push_styled(p.border, &format!("{HORIZONTAL}{HORIZONTAL} "));
	line.push_styled(p.accent, &spinner.to_string());
	line.push(" ");
	line.push_styled(p.muted, &elapsed_str);

	// Helper to append a segment only if it fits cleanly inside `cols`.
	let mut try_seg = |style: &str, text: &str| {
		let needed = 3 + width(text);
		if line.width() + needed <= cols {
			line.push_styled(p.border, " \u{00b7} ");
			line.push_styled(style, text);
		}
	};

	if cols >= 78 {
		// Show top active compute kind(s) and inner transfer kind(s) with rate.
		let mut shown_compute = false;
		for &(name, count, _, is_byte) in &active_by_kind {
			if is_byte {
				continue;
			}
			shown_compute = true;
			try_seg(p.accent, &format!("\u{25b8} {count} {name}"));
		}
		if !shown_compute && total_running > 0 {
			try_seg(p.accent, &format!("\u{25b8} {total_running} running"));
		}
		if total_transfers > 0 {
			let transfer_name = active_by_kind
				.iter()
				.find(|(_, _, _, is_byte)| *is_byte)
				.map_or("transferring", |(n, ..)| *n);
			let label = if total_bps >= 1024.0 {
				format!(
					"\u{2193} {total_transfers} {transfer_name} ({})",
					fmt_rate_bytes(total_bps)
				)
			} else {
				format!("\u{2193} {total_transfers} {transfer_name}")
			};
			try_seg(p.info, &label);
		}
		if total_waiting > 0 {
			try_seg(p.muted, &format!("\u{25c7} {total_waiting} waiting"));
		}
		if total_failed > 0 {
			try_seg(p.error, &format!("\u{2717} {total_failed} failed"));
		}
		if total_skipped > 0 {
			try_seg(p.muted, &format!("\u{2298} {total_skipped} skipped"));
		}
		if total_done > 0 {
			try_seg(p.success, &format!("\u{2713} {total_done} done"));
		}
	} else {
		// Compact narrow summary: spare space after every glyph for Iosevka, and put failures
		// ahead of done/waiting so errors are never the first thing dropped at ~45 columns.
		if total_running > 0 {
			try_seg(p.accent, &format!("\u{25b8} {total_running}"));
		}
		if total_transfers > 0 {
			let label = if total_bps >= 1024.0 {
				format!("\u{2193} {total_transfers} {}", fmt_rate_bytes(total_bps))
			} else {
				format!("\u{2193} {total_transfers}")
			};
			try_seg(p.info, &label);
		}
		if total_failed > 0 {
			try_seg(p.error, &format!("\u{2717} {total_failed}"));
		}
		if total_skipped > 0 {
			try_seg(p.muted, &format!("\u{2298} {total_skipped}"));
		}
		if total_waiting > 0 {
			try_seg(p.muted, &format!("\u{25c7} {total_waiting}"));
		}
		if total_done > 0 {
			try_seg(p.success, &format!("\u{2713} {total_done}"));
		}
	}

	let rem = cols.saturating_sub(line.width() + 1);
	if rem >= 2 {
		line.push(" ");
		line.push_styled(p.border, &repeat(HORIZONTAL, rem));
	}
	line
}

fn overflow_line(list: &[Bar], hidden: &[usize], cols: usize, p: Palette) -> Line {
	let mut groups: Vec<(&str, usize)> = Vec::new();
	for &at in hidden {
		let name = list[at].label.name();
		if let Some((_, count)) = groups.iter_mut().find(|(n, _)| *n == name) {
			*count += 1;
		} else {
			groups.push((name, 1));
		}
	}
	groups.sort_by_key(|a| std::cmp::Reverse(a.1));

	let mut detail = String::new();
	for (i, (name, count)) in groups.iter().take(4).enumerate() {
		if i > 0 {
			detail.push_str(", ");
		}
		let _ = write!(detail, "{count} {name}");
	}
	if groups.len() > 4 {
		detail.push_str(", \u{2026}");
	}

	let mut line = Line::default();
	if cols < 4 {
		line.push_styled(p.muted, &ellipsis(&format!("+{}", hidden.len()), cols));
		return line;
	}
	let prefix = format!("{LAST_CHILD}{HORIZONTAL}");
	let room = cols.saturating_sub(width(&prefix));
	let full = if detail.is_empty() {
		format!("\u{00b7}\u{00b7}\u{00b7} +{} more", hidden.len())
	} else {
		format!("\u{00b7}\u{00b7}\u{00b7} +{} more ({detail})", hidden.len())
	};
	let text = if width(&full) <= room {
		full
	} else {
		ellipsis(&format!("+{} more", hidden.len()), room)
	};
	line.push_styled(p.border, &prefix);
	line.push_styled(p.muted, &text);
	line
}

fn bar_line(
	list: &[Bar],
	row: &Row,
	_max_label_w: usize,
	spinner: char,
	cols: usize,
	p: Palette,
) -> Line {
	let bar = &list[row.at];
	let state = bar.state();
	let is_waiting = state == State::Waiting;
	let is_done = state == State::Done;
	let is_skipped = state == State::Skipped;
	let is_failed = state == State::Failed;
	let is_bytes = bar.is_bytes();
	let is_transfer = bar.is_transfer();

	// 1. Tree prefix + optional clamped-depth marker.
	let mut tree_prefix = row.rails.clone();
	if row.clamped {
		tree_prefix.push_str("\u{2026}\u{203a}");
	}

	// 2. Status icon + style (every icon followed by a trailing space for Iosevka wide glyphs).
	let (icon, icon_style) = match state {
		State::Failed => ('\u{2717}', p.error),
		State::Done => ('\u{2713}', p.success),
		State::Skipped => ('\u{2298}', p.subtle),
		State::Waiting => ('\u{25c7}', p.muted),
		State::Running => {
			if is_transfer {
				(
					if bar.is_upload() {
						'\u{2191}'
					} else {
						'\u{2193}'
					},
					p.info,
				)
			} else if row.has_direct_children {
				('\u{25be}', p.accent)
			} else {
				(spinner, p.accent)
			}
		}
	};

	// 3. Elapsed time: reserve 5 columns on wide terminals (`>= 66` cols) so rows don't shift
	//    when a build crosses 1 minute (`1m04s`), and keep waiting/unstarted host badges aligned.
	let no_clock = is_waiting || (is_skipped && !bar.entered);
	let elapsed_str = if no_clock {
		if cols >= 66 {
			"     ".to_owned()
		} else {
			String::new()
		}
	} else if cols >= 66 {
		format!("{:>5}", short(bar.elapsed()))
	} else {
		format!("{:>3}", short(bar.elapsed()))
	};
	let age_style = if is_failed {
		p.error
	} else if is_done || is_skipped {
		p.subtle
	} else {
		match bar.elapsed().as_secs() {
			300.. => p.warn,
			_ => p.muted,
		}
	};

	// 4. Right-side progress / size metrics (Oleg's rules: bars without percents, sizes without
	//    bars, remaining first). Open spans that logged an error keep their live bar in red until
	//    they close; skipped/cancelled spans show no bar.
	let mut extent = Line::default();
	if bar.ended.is_none() && !is_skipped {
		if is_bytes {
			extent = format_size_extent(bar, cols, p);
		} else if let Some(len) = bar.length
			&& len > 0
			&& bar.position <= len
		{
			let bar_w = if cols >= 96 {
				14
			} else if cols >= 72 {
				10
			} else if cols >= 44 {
				7
			} else {
				0
			};
			if len <= COUNTABLE {
				extent.push_styled(p.field_val, &bar.position.to_string());
				extent.push_styled(p.muted, &format!("/{len}"));
				if bar_w > 0 {
					extent.push(" ");
				}
			}
			if bar_w > 0 {
				push_bar(
					&mut extent,
					bar.position,
					len,
					bar_w,
					is_waiting,
					is_failed,
					p,
				);
			}
		}
	}

	let badge = bar.label.endpoint_badge();
	let inline_chain = bar.label.inline_chain(row.linked_to_dep);

	// Shared dependencies ("also for <other>") from multiple live `follows_from` dependents.
	let also_for: Vec<&str> = if bar.ended.is_none() && bar.needed_by.len() > 1 {
		bar.needed_by
			.iter()
			.filter_map(|key| list.iter().find(|b| b.key == *key && b.ended.is_none()))
			.skip(1)
			.map(|b| b.label.own())
			.collect()
	} else {
		Vec::new()
	};

	let time_w = if elapsed_str.is_empty() {
		0
	} else {
		width(&elapsed_str)
	};
	let mut right_w = time_w;
	if extent.width() > 0 {
		right_w += extent.width() + usize::from(time_w > 0);
	}

	let prefix_w = width(&tree_prefix) + 2; // icon + space
	if cols < prefix_w + right_w + 6 {
		let mut line = Line::default();
		let text = format!("{tree_prefix}{icon} {}", bar.label.own());
		let label_w = cols.saturating_sub(time_w + usize::from(time_w > 0));
		if label_w >= 6 && time_w > 0 {
			let cut_label = ellipsis(&text, label_w);
			let pad = cols.saturating_sub(width(&cut_label) + time_w);
			line.push_styled(icon_style, &cut_label);
			line.push(&" ".repeat(pad));
			line.push_styled(age_style, &elapsed_str);
		} else {
			line.push_styled(icon_style, &ellipsis(&text, cols));
		}
		return line;
	}

	let badge_shown = badge.and_then(|b| {
		let max_badge = (cols / 5).clamp(10, 20);
		let b = shorten_badge(&b, max_badge);
		let needed = width(&b) + 2;
		(cols >= 66 && prefix_w + 14 + right_w + needed <= cols).then_some(b)
	});
	if let Some(ref b) = badge_shown {
		right_w += width(b) + 2;
	}

	let left_budget = cols.saturating_sub(prefix_w + right_w + 2);

	// Calm label: muted verb + bold subject (or error/muted styling for failed/waiting/skipped).
	let name_style = if is_failed {
		p.error
	} else if is_waiting || is_done || is_skipped {
		p.subtle
	} else if is_transfer {
		p.info
	} else if row.has_direct_children {
		p.bold
	} else {
		p.muted
	};
	let val_style = if is_failed {
		p.error_text
	} else if is_waiting || is_done || is_skipped {
		p.muted
	} else {
		p.bold
	};

	let label_cap = if left_budget > 28 {
		left_budget.min(bar.label.width())
	} else {
		left_budget
	};
	let label_line = bar.label.render_line(p, name_style, val_style, label_cap);
	let mut rem = left_budget.saturating_sub(label_line.width());

	// Message:
	// - Failed: shortened `error` field (stripping /nix/store/<hash>- prefixes) truncated with `…`
	//   so long copy/build errors never vanish from the red row; falls back to news.
	// - Waiting: `waiting for N` while live deps remain, `blocked` provisionally if a dep failed.
	// - Skipped: `cancelled` or `skipped`.
	let mut shown_error_as_msg = false;
	let raw_msg = match state {
		State::Failed => {
			if let Some(err) = bar.label.error() {
				shown_error_as_msg = true;
				shorten_store_paths(err)
			} else {
				news(bar).to_owned()
			}
		}
		State::Waiting => {
			if !bar.waits_for.is_empty() {
				format!("waiting for {}", bar.waits_for.len())
			} else if bar.dep_failed {
				"blocked".to_owned()
			} else {
				let msg = news(bar);
				if msg.is_empty() {
					"waiting".to_owned()
				} else {
					msg.to_owned()
				}
			}
		}
		State::Skipped => {
			if bar.cancelled {
				"cancelled".to_owned()
			} else {
				"skipped".to_owned()
			}
		}
		State::Done => String::new(),
		State::Running => news(bar).to_owned(),
	};
	let msg_text = if !raw_msg.is_empty() && rem >= 5 {
		let cap = if (!also_for.is_empty() || inline_chain.is_some()) && rem > 24 {
			(rem / 2).max(10)
		} else {
			rem.saturating_sub(3)
		};
		let cut_m = ellipsis(&raw_msg, cap);
		rem = rem.saturating_sub(3 + width(&cut_m));
		Some(cut_m)
	} else {
		None
	};

	// `also for <other>` for diamond DAG dependencies.
	let also_text = if !also_for.is_empty() && rem >= 10 {
		let joined = format!("also for {}", also_for.join(", "));
		let cut_a = ellipsis(&joined, rem.saturating_sub(2));
		rem = rem.saturating_sub(2 + width(&cut_a));
		Some(cut_a)
	} else {
		None
	};

	// Optional inline chain breadcrumb (`← a › b`).
	let chain_text = inline_chain.and_then(|ch| {
		if rem < 6 {
			return None;
		}
		let formatted = format_chain(ch, rem.saturating_sub(2));
		if formatted.is_empty() {
			None
		} else {
			rem = rem.saturating_sub(2 + width(&formatted));
			Some(formatted)
		}
	});

	// Remaining structured fields (skip `error` if already rendered as the failure message).
	let mut extras_drawn: Vec<(&str, &str)> = Vec::new();
	for (k, v) in bar.label.rest() {
		if v.is_empty() || (shown_error_as_msg && k == "error") {
			continue;
		}
		let needed = 2 + width(k) + 1 + width(v);
		if needed <= rem {
			rem -= needed;
			extras_drawn.push((k.as_str(), v.as_str()));
		}
	}

	// Assemble line.
	let mut line = Line::default();
	line.push_styled(p.border, &tree_prefix);
	line.push_styled(icon_style, &icon.to_string());
	line.push(" ");
	line.append(&label_line);

	if let Some(ref msg) = msg_text {
		line.push_styled(p.border, " \u{00b7} ");
		line.push_styled(
			if shown_error_as_msg {
				p.error_text
			} else if is_waiting || is_skipped {
				p.subtle
			} else {
				p.muted
			},
			msg,
		);
	}

	if let Some(ref also) = also_text {
		line.push("  ");
		line.push_styled(p.subtle, also);
	}

	if let Some(ref ch) = chain_text {
		line.push("  ");
		let mut parts = ch.split('\u{203a}').peekable();
		while let Some(seg) = parts.next() {
			line.push_styled(p.subtle, seg);
			if parts.peek().is_some() {
				line.push_styled(p.border, "\u{203a}");
			}
		}
	}

	for (k, v) in &extras_drawn {
		line.push("  ");
		line.push_styled(p.field_key, k);
		line.push_styled(p.field_eq, "=");
		line.push_styled(p.field_val, v);
	}

	let has_visible_right = badge_shown.is_some() || extent.width() > 0 || !no_clock;
	if has_visible_right {
		let pad_to_right = cols.saturating_sub(line.width() + right_w);
		if pad_to_right > 0 {
			line.push(&" ".repeat(pad_to_right));
		}

		if let Some(ref b) = badge_shown {
			line.push_styled(p.subtle, b);
			if extent.width() > 0 || !no_clock {
				line.push("  ");
			}
		}

		if extent.width() > 0 {
			line.append(&extent);
			if !no_clock && time_w > 0 {
				line.push(" ");
			}
		}

		if !no_clock && time_w > 0 {
			line.push_styled(age_style, &elapsed_str);
		}
	}
	line
}

/// Formats byte-scale transfer progress with NO bar: remaining first, then total, then rate.
/// Example: `98.0M left of 480M  26.4M/s` (wide), `98.0M left  26.4M/s` (medium), `98M left` (narrow).
fn format_size_extent(bar: &Bar, cols: usize, p: Palette) -> Line {
	let mut line = Line::default();
	let rate = (cols >= 66 && bar.speed.rate >= 1024.0).then(|| fmt_rate_bytes(bar.speed.rate));

	match bar.length {
		Some(len) if len > 0 && bar.position <= len => {
			let left = len.saturating_sub(bar.position);
			if cols >= 82 {
				line.push_styled(p.field_val, &fmt_bytes_compact(left));
				line.push_styled(p.muted, &format!(" left of {}", fmt_bytes_compact(len)));
			} else if cols >= 52 {
				line.push_styled(p.field_val, &fmt_bytes_compact(left));
				line.push_styled(p.muted, " left");
			} else {
				line.push_styled(p.field_val, &fmt_bytes_compact(left));
			}
		}
		_ if bar.position > 0 => {
			line.push_styled(p.field_val, &fmt_bytes_compact(bar.position));
		}
		_ => return line,
	}

	if let Some(ref r) = rate {
		line.push("  ");
		line.push_styled(p.info, r);
	}
	line
}

fn push_bar(
	line: &mut Line,
	position: u64,
	length: u64,
	bar_w: usize,
	is_waiting: bool,
	is_failed: bool,
	p: Palette,
) {
	let ratio = if length == 0 {
		0.0
	} else {
		(position as f64 / length as f64).clamp(0.0, 1.0)
	};
	let half_steps = (ratio * (bar_w * 2) as f64).round() as usize;
	let full = (half_steps / 2).min(bar_w);
	let has_half = half_steps % 2 == 1 && full < bar_w;
	let empty = bar_w.saturating_sub(full + usize::from(has_half));

	let fill_style = if is_failed {
		p.error
	} else if ratio >= 1.0 {
		p.track_done
	} else if is_waiting {
		p.muted
	} else {
		p.track_filled
	};

	if full > 0 || has_half {
		let mut filled = repeat(FILLED, full);
		if has_half {
			filled.push(HALF_FILLED);
		}
		line.push_styled(fill_style, &filled);
	}
	if empty > 0 {
		line.push_styled(p.track_empty, &repeat(HORIZONTAL, empty));
	}
}

fn repeat(c: char, times: usize) -> String {
	std::iter::repeat_n(c, times).collect()
}

/// The message, unless it only repeats the span's label.
fn news(bar: &Bar) -> &str {
	let (name, value) = (bar.label.name(), bar.label.value());
	let message = bar.message.trim();
	if !value.is_empty() && message.starts_with(name) && message.contains(value) {
		return "";
	}
	message
		.strip_prefix(value)
		.and_then(|rest| rest.strip_prefix(": "))
		.unwrap_or(message)
}

fn format_chain(raw: &str, max_w: usize) -> String {
	if max_w < 4 {
		return String::new();
	}
	let normalized = raw.replace("->", "\u{203a}").replace('>', "\u{203a}");
	let parts: Vec<&str> = normalized
		.split('\u{203a}')
		.map(str::trim)
		.filter(|s| !s.is_empty())
		.collect();
	if parts.is_empty() {
		return String::new();
	}
	let full = format!("\u{2190} {}", parts.join(" \u{203a} "));
	if width(&full) <= max_w {
		return full;
	}
	for skip in 1..parts.len() {
		let candidate = format!(
			"\u{2190} \u{2026} \u{203a} {}",
			parts[skip..].join(" \u{203a} ")
		);
		if width(&candidate) <= max_w {
			return candidate;
		}
	}
	let last = *parts.last().expect("non-empty");
	format!("\u{2190} {}", ellipsis(last, max_w.saturating_sub(2)))
}

fn shorten_host(host: &str) -> &str {
	host.split('.')
		.next()
		.filter(|s| !s.is_empty())
		.unwrap_or(host)
}

fn shorten_badge(badge: &str, max_w: usize) -> String {
	if width(badge) <= max_w {
		return badge.to_owned();
	}
	if let Some((from, to)) = badge.split_once('\u{2192}') {
		let short = format!(
			"{} \u{2192} {}",
			shorten_host(from.trim()),
			shorten_host(to.trim())
		);
		return ellipsis(&short, max_w);
	}
	ellipsis(badge, max_w)
}

fn short(time: Duration) -> String {
	match time.as_secs() {
		seconds @ 0..60 => format!("{seconds}s"),
		seconds @ 60..3600 => format!("{}m{:02}s", seconds / 60, seconds % 60),
		seconds => format!("{}h{:02}m", seconds / 3600, seconds / 60 % 60),
	}
}

fn fmt_bytes_compact(b: u64) -> String {
	const KIB: f64 = 1024.0;
	const MIB: f64 = 1024.0 * 1024.0;
	const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
	let f = b as f64;
	if f >= GIB {
		format!("{:.1}G", f / GIB)
	} else if f >= MIB {
		let m = f / MIB;
		if m >= 100.0 {
			format!("{:.0}M", m)
		} else {
			format!("{:.1}M", m)
		}
	} else if f >= KIB {
		format!("{:.0}K", f / KIB)
	} else {
		format!("{b}B")
	}
}

fn fmt_rate_bytes(bps: f64) -> String {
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
