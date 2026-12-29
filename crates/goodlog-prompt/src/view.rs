use goodlog_terminal::style::Palette;
use goodlog_terminal::text::{ellipsis, tail, width, wrap};
use goodlog_terminal::{ColorMode, Line, Size};
use unicode_box_drawing::bc;

use crate::{Form, Question, clean};

const MAX_WIDTH: usize = 88;
const MIN_WIDTH: usize = 20;
const MAX_LABEL: usize = 18;
const MIN_DETAIL_WINDOW: usize = 3;

const HORIZONTAL: char = bc!(rl).char();
const VERTICAL: char = bc!(tb).char();
const TOP_LEFT: char = bc!(rb).char_round();
const TOP_RIGHT: char = bc!(bl).char_round();
const BOTTOM_LEFT: char = bc!(tr).char_round();
const BOTTOM_RIGHT: char = bc!(tl).char_round();
const TEE_LEFT: char = bc!(trb).char();
const TEE_RIGHT: char = bc!(tbl).char();
const MARK: char = bc!(ttbb).char();

struct Fit {
	framed: bool,
	spaced: bool,
	boxed_details: bool,
	boxed_input: bool,
	buttons: bool,
	choices: usize,
}

const FITS: [Fit; 7] = [
	Fit {
		framed: true,
		spaced: true,
		boxed_details: true,
		boxed_input: true,
		buttons: true,
		choices: 8,
	},
	Fit {
		framed: true,
		spaced: false,
		boxed_details: true,
		boxed_input: true,
		buttons: true,
		choices: 8,
	},
	Fit {
		framed: true,
		spaced: false,
		boxed_details: false,
		boxed_input: false,
		buttons: true,
		choices: 6,
	},
	Fit {
		framed: false,
		spaced: false,
		boxed_details: false,
		boxed_input: false,
		buttons: false,
		choices: 4,
	},
	Fit {
		framed: false,
		spaced: false,
		boxed_details: false,
		boxed_input: false,
		buttons: false,
		choices: 3,
	},
	Fit {
		framed: false,
		spaced: false,
		boxed_details: false,
		boxed_input: false,
		buttons: false,
		choices: 2,
	},
	Fit {
		framed: false,
		spaced: false,
		boxed_details: false,
		boxed_input: false,
		buttons: false,
		choices: 1,
	},
];

struct DetailRender {
	lines: Vec<Line>,
	max_scroll: usize,
	page: usize,
}

/// Nothing when the question can't be shown whole (or with a scrollable details viewport).
pub(crate) fn render(form: &mut Form, size: Size, mode: ColorMode) -> Option<Vec<Line>> {
	if size.cols < MIN_WIDTH || size.rows == 0 {
		return None;
	}
	let palette = Palette::for_mode(mode);

	// 1. Prefer showing every single wrapped detail line without scrolling.
	for fit in &FITS {
		let rendered = lines(form, size.cols, fit, palette, None);
		if rendered.lines.len() <= size.rows {
			form.sync_detail_viewport(0, rendered.page);
			return Some(rendered.lines);
		}
	}

	// 2. If details don't fit whole, never truncate them: give details a scrollable viewport
	//    and lock Confirm until the user scrolls to the bottom.
	if !form.details.is_empty() {
		for fit in &FITS {
			let base = lines(form, size.cols, fit, palette, Some(MIN_DETAIL_WINDOW));
			if base.lines.len() > size.rows {
				continue;
			}
			let extra = size.rows - base.lines.len();
			let window = MIN_DETAIL_WINDOW + extra;
			// First compute max_scroll with `window`, sync viewport on `form` so the footer
			// reflects `details_unread()` accurately, then render the final frame.
			let probe = lines(form, size.cols, fit, palette, Some(window));
			form.sync_detail_viewport(probe.max_scroll, probe.page);
			let final_render = lines(form, size.cols, fit, palette, Some(window));
			if final_render.lines.len() <= size.rows {
				form.sync_detail_viewport(final_render.max_scroll, final_render.page);
				return Some(final_render.lines);
			}
		}
	}

	None
}

pub(crate) fn too_small(form: &Form, size: Size, mode: ColorMode) -> Vec<Line> {
	let palette = Palette::for_mode(mode);
	let text = format!(
		"{}: enlarge the terminal to answer, Esc cancels",
		form.title
	);
	let mut line = Line::default();
	line.push_styled(palette.reverse, &ellipsis(&text, size.cols));
	vec![line]
}

fn horizontal(width: usize) -> String {
	std::iter::repeat_n(HORIZONTAL, width).collect()
}

/// Builds a horizontal rule with an optional centered/left-aligned status label, exact width `w`.
fn labelled_rule(
	left: char,
	right: char,
	label: Option<&str>,
	w: usize,
	border_style: &str,
	label_style: &str,
) -> Line {
	let mut line = Line::default();
	let inner = w.saturating_sub(2);
	match label {
		Some(text) if inner >= 6 => {
			let trimmed = ellipsis(text, inner.saturating_sub(4));
			let tail_len = inner.saturating_sub(width(&trimmed) + 3);
			line.push_styled(border_style, &format!("{left}{HORIZONTAL} "));
			line.push_styled(label_style, &trimmed);
			line.push_styled(border_style, &format!(" {}{right}", horizontal(tail_len)));
		}
		_ => {
			line.push_styled(border_style, &format!("{left}{}{right}", horizontal(inner)));
		}
	}
	line
}

fn lines(
	form: &Form,
	cols: usize,
	fit: &Fit,
	p: Palette,
	detail_window: Option<usize>,
) -> DetailRender {
	let is_error = matches!(form.question, Question::Message { error: true });
	let accent = if is_error { p.error } else { p.accent };
	let framed = fit.framed && cols >= 30;
	let card_w = cols.min(MAX_WIDTH);
	let inner = if framed { card_w - 4 } else { card_w - 2 };

	let mut out: Vec<Line> = Vec::new();
	let mut max_scroll = 0usize;
	let mut detail_page = 1usize;

	let push_row = |out: &mut Vec<Line>, content: Line| {
		if framed {
			let mut line = Line::default();
			line.push_styled(p.border, &VERTICAL.to_string());
			line.push(" ");
			let pad = inner.saturating_sub(content.width());
			line.append(&content);
			if pad > 0 {
				line.push(&" ".repeat(pad));
			}
			line.push(" ");
			line.push_styled(p.border, &VERTICAL.to_string());
			out.push(line);
		} else {
			let mut line = Line::default();
			line.push(" ");
			line.append(&content);
			out.push(line);
		}
	};

	let push_blank = |out: &mut Vec<Line>| {
		if fit.spaced {
			push_row(out, Line::default());
		}
	};

	let push_divider = |out: &mut Vec<Line>| {
		if framed {
			let mut line = Line::default();
			line.push_styled(
				p.border,
				&format!("{TEE_LEFT}{}{TEE_RIGHT}", horizontal(card_w - 2)),
			);
			out.push(line);
		}
	};

	// Top border or rule.
	if framed {
		let mut top = Line::default();
		top.push_styled(
			p.border,
			&format!("{TOP_LEFT}{}{TOP_RIGHT}", horizontal(card_w - 2)),
		);
		out.push(top);
	} else {
		let mut rule = Line::default();
		rule.push_styled(accent, &horizontal(card_w));
		out.push(rule);
	}

	// Source breadcrumb bar with signature orange/red left bar `┃` and optional `+N waiting` badge.
	// Never truncates `source` so the asking program at the end of a long chain is always visible
	// (if it cannot fit in the terminal, `render()` refuses to ask via `too_small`).
	let waiting_badge = (form.waiting > 0).then(|| format!("+{} waiting", form.waiting));
	let has_header = !form.source.is_empty() || waiting_badge.is_some();
	if has_header {
		let mut source_lines = wrap(&form.source, inner.saturating_sub(2).max(4), usize::MAX);
		if source_lines.is_empty() {
			source_lines.push(String::new());
		}
		for (i, seg) in source_lines.iter().enumerate() {
			let mut row = Line::default();
			if i == 0 {
				row.push_styled(accent, &MARK.to_string());
				row.push(" ");
			} else {
				row.push("  ");
			}
			let mut parts = seg.split('\u{203a}').peekable();
			while let Some(part) = parts.next() {
				row.push_styled(p.muted, part);
				if parts.peek().is_some() {
					row.push_styled(p.border, "\u{203a}");
				}
			}
			if i == 0
				&& let Some(ref badge) = waiting_badge
				&& row.width() + 2 + width(badge) <= inner
			{
				let gap = inner.saturating_sub(row.width() + width(badge));
				row.push(&" ".repeat(gap));
				row.push_styled(p.subtle, badge);
			}
			push_row(&mut out, row);
		}
		push_divider(&mut out);
	}

	push_blank(&mut out);

	// Title (never truncated).
	if !form.title.is_empty() {
		let title_lines = wrap(&form.title, inner.saturating_sub(2).max(4), usize::MAX);
		for (i, t) in title_lines.iter().enumerate() {
			let mut row = Line::default();
			if !has_header && i == 0 {
				row.push_styled(accent, &MARK.to_string());
				row.push(" ");
			} else if !has_header {
				row.push("  ");
			}
			row.push_styled(if is_error { p.error } else { p.bold }, t);
			push_row(&mut out, row);
		}
	}

	// Message body (never truncated silently).
	for msg in wrap(&form.message, inner, usize::MAX) {
		let mut row = Line::default();
		row.push(&msg);
		push_row(&mut out, row);
	}

	// Details table — NEVER truncates detail values silently. Wraps every value in full and,
	// when `detail_window` is active, presents a scrollable viewport with clear scroll markers.
	let mut unread = false;
	if !form.details.is_empty() {
		push_blank(&mut out);
		let boxed = fit.boxed_details && framed && inner >= 28;
		let table_inner = if boxed { inner - 4 } else { inner };
		let label_w = form
			.details
			.iter()
			.map(|(label, _)| width(label))
			.max()
			.unwrap_or(0)
			.min(MAX_LABEL.min(table_inner / 3));
		let val_w = table_inner.saturating_sub(label_w + 2).max(4);

		// Build all wrapped detail lines without truncation (neither labels nor values are cut).
		let mut all_detail_rows: Vec<(String, String)> = Vec::new();
		for (name, value) in &form.details {
			let mut names = if label_w > 0 {
				wrap(name, label_w, usize::MAX)
			} else {
				Vec::new()
			};
			if names.is_empty() {
				names.push(String::new());
			}
			let mut values = wrap(value, val_w, usize::MAX);
			if values.is_empty() {
				values.push(String::new());
			}
			let needed = names.len().max(values.len());
			for i in 0..needed {
				let n = names.get(i).cloned().unwrap_or_default();
				let v = values.get(i).cloned().unwrap_or_default();
				all_detail_rows.push((n, v));
			}
		}

		let total_rows = all_detail_rows.len();
		let (start, visible_count, below) = match detail_window {
			Some(win) if total_rows > win => {
				// If unboxed, reserve 1 row for the scroll indicator banner so callers never
				// exceed `size.rows`.
				let usable = if boxed {
					win
				} else {
					win.saturating_sub(1).max(1)
				};
				max_scroll = total_rows.saturating_sub(usable);
				detail_page = usable;
				let start = form.detail_scroll.min(max_scroll);
				let below = total_rows.saturating_sub(start + usable);
				(start, usable, below)
			}
			_ => {
				detail_page = total_rows.max(1);
				(0, total_rows, 0)
			}
		};

		let above = start;
		if boxed {
			let top_label = (above > 0).then(|| format!("\u{25b2} {above} above (PgUp)"));
			let top = labelled_rule(
				bc!(rb).char(),
				bc!(bl).char(),
				top_label.as_deref(),
				inner,
				p.border,
				p.muted,
			);
			push_row(&mut out, top);
		}

		for (name_text, val_line) in all_detail_rows.iter().skip(start).take(visible_count) {
			let mut row = Line::default();
			if boxed {
				row.push_styled(p.border, &VERTICAL.to_string());
				row.push(" ");
			}
			let pad = label_w.saturating_sub(width(name_text)) + 2;
			row.push_styled(p.muted, name_text);
			row.push(&" ".repeat(pad));
			row.push(val_line);
			if boxed {
				let right_pad = inner.saturating_sub(row.width() + 2);
				if right_pad > 0 {
					row.push(&" ".repeat(right_pad));
				}
				row.push(" ");
				row.push_styled(p.border, &VERTICAL.to_string());
			}
			push_row(&mut out, row);
		}

		if boxed {
			let bot_label = if below > 0 {
				Some(format!("\u{25bc} {below} more below (PgDn)"))
			} else if max_scroll > 0 {
				Some("\u{2713} end of details".to_owned())
			} else {
				None
			};
			let bot_style = if below > 0 { p.warn } else { p.success };
			let bot = labelled_rule(
				bc!(tr).char(),
				bc!(tl).char(),
				bot_label.as_deref(),
				inner,
				if below > 0 { p.accent } else { p.border },
				bot_style,
			);
			push_row(&mut out, bot);
		} else if max_scroll > 0 {
			let mut status = Line::default();
			let text = if below > 0 {
				format!("\u{25bc} {below} more below (PgDn)")
			} else {
				format!("\u{25b2} {above} above \u{00b7} end of details")
			};
			status.push_styled(
				if below > 0 { p.warn } else { p.muted },
				&ellipsis(&text, inner),
			);
			push_row(&mut out, status);
		}
		unread = max_scroll > 0 && below > 0 && !form.detail_seen_bottom;
	}

	// Interactive Question body (Choices or Text/Password input).
	let mut hints: Vec<String> = Vec::new();
	match &form.question {
		Question::Choice(variants) => {
			push_blank(&mut out);
			let first = form
				.selected
				.saturating_sub(fit.choices / 2)
				.min(variants.len().saturating_sub(fit.choices));
			let shown_variants = variants.iter().enumerate().skip(first).take(fit.choices);
			let no_color = p.mode == ColorMode::None;
			// Wrap every visible choice in full (never truncate with ellipsis); if the wrapped
			// selected choice cannot fit in `size.rows`, `render()` refuses to ask via `too_small`.
			let label_room = if no_color {
				inner.saturating_sub(6)
			} else {
				inner.saturating_sub(5)
			}
			.max(4);

			for (index, variant) in shown_variants {
				let is_sel = index == form.selected;
				let mut wrapped = wrap(variant, label_room, usize::MAX);
				if wrapped.is_empty() {
					wrapped.push(String::new());
				}
				if is_sel {
					for (line_idx, seg) in wrapped.iter().enumerate() {
						let mut row = Line::default();
						if no_color {
							let marker = if line_idx == 0 {
								format!("{MARK} \u{25b8} ")
							} else {
								format!("{MARK}   ")
							};
							row.push(&marker);
							row.push(seg);
							if line_idx == 0 {
								let gap = inner.saturating_sub(4 + width(seg) + 2);
								row.push(&" ".repeat(gap));
								row.push("\u{2713} ");
							}
						} else {
							row.push_styled(p.selected_bar, &MARK.to_string());
							row.push_styled(p.selected_row, " ");
							row.push_styled(p.selected_row, seg);
							if line_idx == 0 {
								let gap = inner.saturating_sub(2 + width(seg) + 2);
								if gap > 0 {
									row.push_styled(p.selected_row, &" ".repeat(gap));
								}
								row.push_styled(p.selected_check, "\u{2713}");
								row.push_styled(p.selected_row, " ");
							} else {
								let gap = inner.saturating_sub(2 + width(seg));
								if gap > 0 {
									row.push_styled(p.selected_row, &" ".repeat(gap));
								}
							}
						}
						push_row(&mut out, row);
					}
				} else {
					let prefix = if no_color { "    " } else { "  " };
					for seg in &wrapped {
						let mut row = Line::default();
						row.push(prefix).push(seg);
						push_row(&mut out, row);
					}
				}
			}

			if variants.len() > fit.choices {
				hints.push(format!(
					"\u{2191} \u{2193} {}/{}",
					form.selected + 1,
					variants.len()
				));
			} else {
				hints.push("\u{2191} \u{2193} select".to_owned());
			}
		}
		Question::Text { echo } => {
			push_blank(&mut out);
			let shown = if *echo {
				clean(&form.entered, false)
			} else {
				"\u{2022}".repeat(form.entered.chars().count())
			};
			let placeholder = if *echo {
				"Type answer\u{2026}"
			} else {
				"Type password\u{2026}"
			};
			let boxed_input = fit.boxed_input && framed && inner >= 24;
			let no_color = p.mode == ColorMode::None;

			if boxed_input {
				let mut top = Line::default();
				top.push_styled(
					accent,
					&format!("{TOP_LEFT}{}{TOP_RIGHT}", horizontal(inner - 2)),
				);
				push_row(&mut out, top);

				let field_w = inner - 4;
				let mut mid = Line::default();
				mid.push_styled(accent, &VERTICAL.to_string());
				mid.push(" ");
				if shown.is_empty() {
					if no_color {
						mid.push("\u{258c}");
						let ph = ellipsis(placeholder, field_w.saturating_sub(2));
						if !ph.is_empty() {
							mid.push(" ").push(&ph);
						}
					} else {
						mid.push_styled(p.cursor, " ");
						let ph = ellipsis(placeholder, field_w.saturating_sub(2));
						if !ph.is_empty() {
							mid.push(" ").push_styled(p.placeholder, &ph);
						}
					}
				} else {
					let visible = tail(&shown, field_w.saturating_sub(1));
					mid.push(visible);
					if no_color {
						mid.push("\u{258c}");
					} else {
						mid.push_styled(p.cursor, " ");
					}
				}
				let right_pad = inner.saturating_sub(mid.width() + 2);
				if right_pad > 0 {
					mid.push(&" ".repeat(right_pad));
				}
				mid.push(" ");
				mid.push_styled(accent, &VERTICAL.to_string());
				push_row(&mut out, mid);

				let mut bot = Line::default();
				bot.push_styled(
					accent,
					&format!("{BOTTOM_LEFT}{}{BOTTOM_RIGHT}", horizontal(inner - 2)),
				);
				push_row(&mut out, bot);
			} else {
				let mut row = Line::default();
				row.push_styled(accent, &MARK.to_string());
				row.push(" ");
				let field_w = inner.saturating_sub(3);
				if shown.is_empty() {
					if no_color {
						row.push("\u{258c}");
					} else {
						row.push_styled(p.cursor, " ");
						let ph = ellipsis(placeholder, field_w.saturating_sub(2));
						if !ph.is_empty() {
							row.push(" ").push_styled(p.placeholder, &ph);
						}
					}
				} else {
					row.push(tail(&shown, field_w));
					if no_color {
						row.push("\u{258c}");
					} else {
						row.push_styled(p.cursor, " ");
					}
				}
				push_row(&mut out, row);
			}

			hints.push("^U clear".to_owned());
		}
		Question::Message { .. } => {}
	}

	if max_scroll > 0 {
		hints.push("PgUp/PgDn scroll".to_owned());
	}

	// Footer divider + action buttons and hints.
	push_blank(&mut out);
	let show_buttons = fit.buttons && framed && inner >= 32;
	if show_buttons {
		push_divider(&mut out);
		let mut footer = Line::default();
		let has_cancel = !matches!(form.question, Question::Message { .. });
		let (primary_label, key_label) = if unread {
			("More", "PgDn")
		} else if has_cancel {
			("Confirm", "Enter")
		} else {
			("Close", "Enter")
		};

		let btn_block = build_buttons(primary_label, key_label, has_cancel, is_error, unread, p);
		let left_room = inner.saturating_sub(btn_block.width() + 2);

		let mut left_hints = hints.clone();
		left_hints.push("^C stop".to_owned());
		let full_hints = left_hints.join("  \u{00b7}  ");
		let hint_text = if width(&full_hints) <= left_room {
			full_hints
		} else if let Some(first) = hints.first()
			&& width(first) <= left_room
		{
			first.clone()
		} else {
			ellipsis(&full_hints, left_room)
		};

		footer.push_styled(p.muted, &hint_text);
		let gap = inner.saturating_sub(footer.width() + btn_block.width());
		if gap > 0 {
			footer.push(&" ".repeat(gap));
		}
		footer.append(&btn_block);
		push_row(&mut out, footer);
	} else {
		let is_msg = matches!(form.question, Question::Message { .. });
		if unread {
			hints.push("PgDn scroll".to_owned());
		} else if is_msg {
			hints.push("Enter close".to_owned());
		} else {
			hints.push("Enter confirm".to_owned());
		}
		if !is_msg {
			hints.push("Esc cancel".to_owned());
		}
		hints.push("^C stop".to_owned());
		let full = hints.join("  \u{00b7}  ");
		let chosen = if width(&full) <= inner {
			full
		} else {
			// Keep confirm/scroll and cancel keys visible even below 30 columns.
			let compact = if unread {
				if is_msg { "PgDn" } else { "PgDn \u{00b7} Esc" }
			} else if is_msg {
				"Enter close"
			} else {
				"Enter ok \u{00b7} Esc no"
			};
			ellipsis(compact, inner)
		};
		let mut row = Line::default();
		row.push_styled(p.muted, &chosen);
		push_row(&mut out, row);
	}

	// Outer bottom rounded border.
	if framed {
		let mut bot = Line::default();
		bot.push_styled(
			p.border,
			&format!("{BOTTOM_LEFT}{}{BOTTOM_RIGHT}", horizontal(card_w - 2)),
		);
		out.push(bot);
	}

	DetailRender {
		lines: out,
		max_scroll,
		page: detail_page,
	}
}

fn build_buttons(
	primary_label: &str,
	key_label: &str,
	has_cancel: bool,
	is_error: bool,
	unread: bool,
	p: Palette,
) -> Line {
	let mut line = Line::default();
	if p.mode == ColorMode::None {
		if has_cancel {
			line.push("(Cancel Esc)  ");
		}
		line.push(&format!("[{primary_label} {key_label}]"));
		return line;
	}

	if has_cancel {
		line.push_styled(p.btn_secondary, " Cancel ");
		line.push_styled(p.btn_secondary_key, "Esc ");
		line.push("  ");
	}
	let (bg, key_bg) = if unread {
		(p.btn_secondary, p.btn_secondary_key)
	} else if is_error {
		(p.btn_error, p.btn_error_key)
	} else {
		(p.btn_primary, p.btn_primary_key)
	};
	line.push_styled(bg, &format!(" {primary_label} "));
	line.push_styled(key_bg, &format!("{key_label} "));
	line
}

#[cfg(test)]
mod tests {
	use goodlog_terminal::text::width;
	use goodlog_terminal::{ColorMode, Key, Line, Size};

	use super::render;
	use crate::{Answer, Flow, Form, Prompt, Question};

	fn plain(form: &mut Form, cols: usize, rows: usize, mode: ColorMode) -> Option<Vec<String>> {
		let lines = render(form, Size { cols, rows }, mode)?;
		Some(lines.iter().map(unstyled).collect())
	}

	fn unstyled(line: &Line) -> String {
		goodlog_terminal::text::plain(line.styled())
	}

	#[test]
	fn shows_every_part_in_house_style_card() {
		let prompt = Prompt {
			source: vec!["ssh host: a".to_owned(), "gpg".to_owned()],
			title: "Sign".to_owned(),
			message: "Allow it?".to_owned(),
			details: vec![
				("Key".to_owned(), "a@b".to_owned()),
				("Fingerprint".to_owned(), "A1B2".to_owned()),
			],
		};
		let mut form = Form::new(
			&prompt,
			Question::Choice(vec!["No".to_owned(), "Yes".to_owned()]),
		);
		form.press(Key::Down);
		let lines = plain(&mut form, 70, 40, ColorMode::TrueColor).expect("fits");
		let joined = lines.join("\n");
		assert!(lines[0].starts_with('\u{256d}') && lines[0].ends_with('\u{256e}'));
		assert!(joined.contains("ssh host: a  \u{203a}  gpg"));
		assert!(joined.contains("Sign"));
		assert!(joined.contains("Allow it?"));
		assert!(joined.contains("Key"));
		assert!(joined.contains("a@b"));
		assert!(joined.contains("Fingerprint"));
		assert!(joined.contains("A1B2"));
		assert!(joined.contains("Yes") && joined.contains('\u{2713}'));
		assert!(joined.contains("Cancel") && joined.contains("Confirm Enter"));
		assert!(
			lines.last().unwrap().starts_with('\u{2570}')
				&& lines.last().unwrap().ends_with('\u{256f}')
		);
	}

	#[test]
	fn long_dangerous_command_is_never_hidden_and_blocks_confirm_until_scrolled() {
		let harmless = (0..32)
			.map(|i| format!("--check-step-{i}=ok"))
			.collect::<Vec<_>>()
			.join(" ");
		let cmd = format!("bash -c \"echo start {harmless} && rm -rf /LAST\"");
		let prompt = Prompt {
			source: vec!["host".to_owned(), "polkit".to_owned()],
			title: "Run command".to_owned(),
			message: "Allow this command?".to_owned(),
			details: vec![("Program".to_owned(), cmd)],
		};
		let mut form = Form::new(
			&prompt,
			Question::Choice(vec!["No".to_owned(), "Yes".to_owned()]),
		);
		form.press(Key::Down); // select "Yes"

		// Tall terminal: entire command including the dangerous tail is visible immediately.
		let tall = plain(&mut form, 70, 40, ColorMode::TrueColor)
			.expect("fits tall")
			.join("\n");
		assert!(tall.contains("rm -rf") && tall.contains("/LAST"), "{tall}");
		assert!(tall.contains("Confirm Enter"), "{tall}");

		// Tight terminal (18 rows): details become scrollable, dangerous tail is initially below,
		// a clear "more below" marker is shown, and Enter scrolls instead of confirming!
		let mut form = Form::new(
			&prompt,
			Question::Choice(vec!["No".to_owned(), "Yes".to_owned()]),
		);
		form.press(Key::Down);
		let first = plain(&mut form, 60, 18, ColorMode::TrueColor)
			.expect("fits scrollable")
			.join("\n");
		assert!(!first.contains("/LAST"), "{first}");
		assert!(first.contains("more below (PgDn)"), "{first}");
		assert!(first.contains("More PgDn"), "{first}");
		assert!(!first.contains("Confirm Enter"), "{first}");

		// Rapid or held Enter (20 presses) while details are unread MUST NOT scroll or confirm!
		for _ in 0..20 {
			assert!(matches!(form.press(Key::Enter), Flow::Open));
		}
		let still_top = plain(&mut form, 60, 18, ColorMode::TrueColor)
			.expect("fits")
			.join("\n");
		assert!(!still_top.contains("/LAST"), "{still_top}");
		assert!(still_top.contains("more below (PgDn)"), "{still_top}");

		// Buffered PgDn + Enter BEFORE the bottom has been rendered MUST NOT confirm either!
		for _ in 0..20 {
			assert!(matches!(form.press(Key::PageDown), Flow::Open));
		}
		assert!(
			matches!(form.press(Key::Enter), Flow::Open),
			"confirmed before the bottom of details was ever rendered!"
		);

		// Once rendered on screen, the dangerous tail is visible and Confirm Enter unlocks.
		let bottom = plain(&mut form, 60, 18, ColorMode::TrueColor)
			.expect("fits")
			.join("\n");
		assert!(
			bottom.contains("rm -rf") && bottom.contains("/LAST"),
			"{bottom}"
		);
		assert!(bottom.contains("Confirm Enter"), "{bottom}");

		// Now a separate Enter press after rendering the end confirms.
		assert!(matches!(
			form.press(Key::Enter),
			Flow::Answered(Answer::Chosen(1))
		));
	}

	#[test]
	fn over_2000_char_detail_and_many_details_are_never_cut() {
		// > 2500 characters in a single detail, plus > 8 details total, with dangerous tails at
		// both ends. Nothing may be truncated by clean() or MAX_DETAILS.
		let long_cmd = format!("{}&& rm -rf /LAST_OVER_2000", "argument ".repeat(285));
		assert!(long_cmd.chars().count() > 2500);
		let mut details: Vec<(String, String)> = (1..=10)
			.map(|i| (format!("Field {i}"), format!("value-{i}")))
			.collect();
		details.push(("Command".to_owned(), long_cmd));
		details.push(("Final".to_owned(), "rm -rf /DETAIL_12".to_owned()));

		let prompt = Prompt {
			source: vec!["ssh host: prod".to_owned(), "sudo".to_owned()],
			title: "Execute".to_owned(),
			message: "Allow this command?".to_owned(),
			details,
		};
		let mut form = Form::new(
			&prompt,
			Question::Choice(vec!["No".to_owned(), "Yes".to_owned()]),
		);
		form.press(Key::Down);

		let first = plain(&mut form, 72, 22, ColorMode::None)
			.expect("fits scrollable")
			.join("\n");
		assert!(first.contains("more below (PgDn)"), "{first}");
		assert!(!first.contains("/LAST_OVER_2000"), "{first}");

		// Rapid Enter while unread does nothing.
		for _ in 0..30 {
			assert!(matches!(form.press(Key::Enter), Flow::Open));
		}

		// Scroll all the way to the end with PgDn and verify BOTH dangerous tails appear in full.
		let mut saw_over_2000 = false;
		let mut saw_detail_12 = false;
		for _ in 0..40 {
			form.press(Key::PageDown);
			let frame = plain(&mut form, 72, 22, ColorMode::None)
				.expect("fits")
				.join("\n");
			if frame.contains("rm -rf") && frame.contains("/LAST_OVER_2000") {
				saw_over_2000 = true;
			}
			if frame.contains("/DETAIL_12") {
				saw_detail_12 = true;
			}
			if frame.contains("end of details") {
				assert!(frame.contains("Confirm Enter"), "{frame}");
				break;
			}
		}
		assert!(saw_over_2000, "2500+ char command tail was truncated!");
		assert!(saw_detail_12, "12th detail was truncated!");
		assert!(matches!(
			form.press(Key::Enter),
			Flow::Answered(Answer::Chosen(1))
		));
	}

	#[test]
	fn long_source_and_message_are_never_truncated() {
		let prompt = Prompt {
			source: vec![
				"ssh bastion-eu-west-1.internal.delta.rocks".to_owned(),
				"ssh build-host-02.internal.delta.rocks".to_owned(),
				"sudo".to_owned(),
				"gpg-agent-askpass".to_owned(),
			],
			title: "Authorize".to_owned(),
			message: format!(
				"{} && rm -rf /END_OF_MESSAGE",
				"execute-deployment-step ".repeat(18)
			),
			details: vec![],
		};
		let mut form = Form::new(
			&prompt,
			Question::Choice(vec!["No".to_owned(), "Yes".to_owned()]),
		);

		// When the terminal is tall enough, the asking program AND the end of message appear whole.
		let full = plain(&mut form, 54, 40, ColorMode::None)
			.expect("fits in 40 rows")
			.join("\n");
		assert!(full.contains("gpg-agent-askpass"), "source cut:\n{full}");
		assert!(full.contains("/END_OF_MESSAGE"), "message cut:\n{full}");

		// When the terminal is too short to show them whole, refuse to ask rather than truncating.
		assert!(plain(&mut form, 54, 10, ColorMode::None).is_none());
	}

	#[test]
	fn long_choices_differing_only_at_the_end_are_never_truncated() {
		let shared = "Allow remote host prod-eu-01.delta.rocks to run deployment action with elevated permissions on ";
		let safe = format!("{shared}staging-safe");
		let danger = format!("{shared}prod-wipe-all");
		let prompt = Prompt {
			source: vec!["ssh host: prod-eu-01".to_owned(), "polkit".to_owned()],
			title: "Choose action".to_owned(),
			message: "Select what to allow:".to_owned(),
			details: vec![],
		};
		let mut form = Form::new(&prompt, Question::Choice(vec![safe, danger]));

		// At 56 cols each choice wraps across multiple lines; BOTH endings must be shown in full.
		let wide_enough = plain(&mut form, 56, 26, ColorMode::TrueColor)
			.expect("fits at 56x26")
			.join("\n");
		assert!(
			wide_enough.contains("staging-safe") && wide_enough.contains("prod-wipe-all"),
			"choices truncated:\n{wide_enough}"
		);
		assert!(!wide_enough.contains('\u{2026}'), "{wide_enough}");

		// At a tighter height (9 rows) where only one 3-line wrapped choice fits, the selected
		// choice is shown in full, and moving Down reveals the second choice in full.
		let tight_first = plain(&mut form, 56, 9, ColorMode::None)
			.expect("fits selected choice at 56x9")
			.join("\n");
		assert!(tight_first.contains("staging-safe"), "{tight_first}");
		assert!(!tight_first.contains("prod-wipe-all"), "{tight_first}");

		form.press(Key::Down);
		let tight_second = plain(&mut form, 56, 9, ColorMode::None)
			.expect("fits second choice at 56x9")
			.join("\n");
		assert!(tight_second.contains("prod-wipe-all"), "{tight_second}");
		assert!(!tight_second.contains("staging-safe"), "{tight_second}");

		// When even the single selected wrapped choice cannot fit, refuse to ask (Confirm blocked).
		assert!(plain(&mut form, 56, 6, ColorMode::None).is_none());
	}

	#[test]
	fn long_detail_label_is_never_truncated() {
		let prompt = Prompt {
			title: "Authorize".to_owned(),
			details: vec![(
				"Remote Authorization TARGET_LABEL_END".to_owned(),
				"db-prod-01".to_owned(),
			)],
			..Prompt::default()
		};
		let mut form = Form::new(
			&prompt,
			Question::Choice(vec!["No".to_owned(), "Yes".to_owned()]),
		);
		let frame = plain(&mut form, 60, 24, ColorMode::None)
			.expect("fits")
			.join("\n");
		assert!(
			frame.contains("TARGET_LABEL_END") && frame.contains("db-prod-01"),
			"detail label truncated:\n{frame}"
		);
	}

	#[test]
	fn narrow_prompt_below_30_cols_keeps_confirm_and_cancel_keys() {
		let prompt = Prompt {
			title: "Sign".to_owned(),
			message: "Allow?".to_owned(),
			..Prompt::default()
		};
		let mut form = Form::new(
			&prompt,
			Question::Choice(vec!["No".to_owned(), "Yes".to_owned()]),
		);
		let narrow = plain(&mut form, 24, 16, ColorMode::None)
			.expect("fits at 24 cols")
			.join("\n");
		assert!(
			narrow.contains("Enter") && narrow.contains("Esc"),
			"missing confirm/cancel keys at 24 cols:\n{narrow}"
		);
	}

	#[test]
	fn escape_always_cancels_even_with_unread_details() {
		let cmd = "arg ".repeat(200) + "&& rm -rf /LAST";
		let prompt = Prompt {
			title: "Run".to_owned(),
			details: vec![("Program".to_owned(), cmd)],
			..Prompt::default()
		};
		let mut form = Form::new(
			&prompt,
			Question::Choice(vec!["No".to_owned(), "Yes".to_owned()]),
		);
		let _ = plain(&mut form, 50, 16, ColorMode::TrueColor).expect("fits");
		assert!(form.details_unread());
		assert!(matches!(form.press(Key::Escape), Flow::Cancelled));
	}

	#[test]
	fn no_color_emits_zero_escape_sequences() {
		let prompt = Prompt {
			source: vec!["fleet".to_owned(), "gpg".to_owned()],
			title: "Sign".to_owned(),
			message: "Proceed?".to_owned(),
			details: vec![("Host".to_owned(), "eu-west-1".to_owned())],
		};
		let mut form = Form::new(
			&prompt,
			Question::Choice(vec!["No".to_owned(), "Yes".to_owned()]),
		);
		let lines = render(&mut form, Size { cols: 70, rows: 30 }, ColorMode::None).expect("fits");
		for line in &lines {
			assert!(
				!line.styled().contains('\x1b'),
				"escape found in NO_COLOR output: {:?}",
				line.styled()
			);
		}
	}

	#[test]
	fn a_password_is_never_drawn() {
		let mut form = Form::new(&Prompt::default(), Question::Text { echo: false });
		form.press(Key::Text("hunter2".to_owned()));
		let lines = plain(&mut form, 60, 40, ColorMode::TrueColor)
			.expect("fits")
			.join("\n");
		assert!(!lines.contains("hunter2"));
		assert!(lines.contains(&"\u{2022}".repeat(7)));
	}

	#[test]
	fn fits_or_refuses_but_never_overflows() {
		let prompt = Prompt {
			title: "T".repeat(300),
			message: "word ".repeat(400),
			details: (0..6)
				.map(|i| (format!("L{i}"), "\u{4f60}".repeat(100)))
				.collect(),
			source: vec!["ssh host: build-01".to_owned(), "gpg".to_owned()],
		};
		let variants = (0..30).map(|i| i.to_string().repeat(90)).collect();
		let mut form = Form::new(&prompt, Question::Choice(variants));
		for mode in [
			ColorMode::TrueColor,
			ColorMode::Ansi256,
			ColorMode::Ansi16,
			ColorMode::None,
		] {
			for cols in (20..130).step_by(3) {
				for rows in 1..60 {
					let Some(lines) = render(&mut form, Size { cols, rows }, mode) else {
						continue;
					};
					assert!(
						lines.len() <= rows,
						"{cols}x{rows}: {} > {rows}",
						lines.len()
					);
					for line in lines {
						assert_eq!(line.width(), width(&unstyled(&line)));
						assert!(line.width() <= cols, "{cols}: {line:?}");
					}
				}
			}
		}
		assert!(plain(&mut form, 80, 6, ColorMode::TrueColor).is_none());
	}

	#[test]
	fn waiting_queue_badge_renders_in_header() {
		let prompt = Prompt {
			title: "Authorize deploy".into(),
			message: "Proceed?".into(),
			details: vec![],
			source: vec!["fleet".into()],
		};
		let mut form = Form::new(
			&prompt,
			Question::Choice(vec!["Allow".into(), "Deny".into()]),
		);
		form.waiting = 2;
		let lines = plain(&mut form, 72, 20, ColorMode::None).expect("fits");
		let joined = lines.join("\n");
		assert!(
			joined.contains("+2 waiting"),
			"expected '+2 waiting' badge in header, got:\n{joined}"
		);
	}
}
