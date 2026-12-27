use goodlog_terminal::text::{cut, tail, width, wrap};
use goodlog_terminal::{Line, Size};

use crate::{Form, Question, clean};

const MAX_WIDTH: usize = 100;
const MIN_WIDTH: usize = 20;
const MAX_LABEL: usize = 20;
const PAD: &str = " ";

const BOLD: &str = "1";
const DIM: &str = "2";
const REVERSE: &str = "7";
const ACCENT: &str = "33";
const RED: &str = "31";

struct Fit {
	message: usize,
	choices: usize,
	spaced: bool,
}

const FITS: [Fit; 5] = [
	Fit {
		message: 12,
		choices: 8,
		spaced: true,
	},
	Fit {
		message: 6,
		choices: 8,
		spaced: true,
	},
	Fit {
		message: 6,
		choices: 8,
		spaced: false,
	},
	Fit {
		message: 3,
		choices: 5,
		spaced: false,
	},
	Fit {
		message: 1,
		choices: 3,
		spaced: false,
	},
];

/// Nothing when the question can't be shown whole.
pub(crate) fn render(form: &Form, size: Size, colors: bool) -> Option<Vec<Line>> {
	if size.cols < MIN_WIDTH {
		return None;
	}
	FITS.iter()
		.map(|fit| lines(form, size.cols, fit, colors))
		.find(|lines| lines.len() <= size.rows)
}

pub(crate) fn too_small(form: &Form, size: Size) -> Vec<Line> {
	let text = format!(
		"{}: enlarge the terminal to answer, Esc cancels",
		form.title
	);
	let mut line = Line::default();
	line.push_styled(REVERSE, &cut(&text, size.cols));
	vec![line]
}

fn row(text: &str) -> Line {
	let mut line = Line::default();
	line.push(PAD).push(text);
	line
}

fn styled(style: &str, text: &str) -> Line {
	let mut line = Line::default();
	line.push(PAD).push_styled(style, text);
	line
}

fn lines(form: &Form, cols: usize, fit: &Fit, colors: bool) -> Vec<Line> {
	let inner = cols.min(MAX_WIDTH) - PAD.len() * 2;
	let frame = match form.question {
		_ if !colors => BOLD,
		Question::Message { error: true } => RED,
		_ => ACCENT,
	};
	let gap = |out: &mut Vec<Line>| {
		if fit.spaced {
			out.push(Line::default());
		}
	};

	let mut rule = Line::default();
	rule.push_styled(frame, &"\u{2500}".repeat(cols));
	let mut out = vec![rule];
	out.extend(
		wrap(&form.source, inner, usize::MAX)
			.iter()
			.map(|line| styled(DIM, line)),
	);
	out.extend(
		wrap(&form.title, inner, 2)
			.iter()
			.map(|line| styled(BOLD, line)),
	);
	out.extend(
		wrap(&form.message, inner, fit.message)
			.iter()
			.map(|line| row(line)),
	);

	if !form.details.is_empty() {
		gap(&mut out);
		let label = form
			.details
			.iter()
			.map(|(label, _)| width(label))
			.max()
			.unwrap_or(0)
			.min(MAX_LABEL.min(inner / 3));
		for (name, value) in &form.details {
			let mut name = cut(name, label);
			let mut values = wrap(value, inner - label - 2, usize::MAX);
			if values.is_empty() {
				values.push(String::new());
			}
			for value in values {
				let fill = " ".repeat(label - width(&name) + 2);
				let mut line = styled(DIM, &name);
				line.push(&fill).push(&value);
				out.push(line);
				name.clear();
			}
		}
	}

	let mut hints = vec![];
	match &form.question {
		Question::Choice(variants) => {
			gap(&mut out);
			let first = form
				.selected
				.saturating_sub(fit.choices / 2)
				.min(variants.len().saturating_sub(fit.choices));
			for (index, variant) in variants.iter().enumerate().skip(first).take(fit.choices) {
				let variant = cut(variant, inner - 2);
				out.push(if index == form.selected {
					let mut line = styled(frame, ">");
					line.push(" ").push_styled(REVERSE, &variant);
					line
				} else {
					row(&format!("  {variant}"))
				});
			}
			hints.push(if variants.len() > fit.choices {
				format!(
					"\u{2191}\u{2193} select {}/{}",
					form.selected + 1,
					variants.len()
				)
			} else {
				"\u{2191}\u{2193} select".to_owned()
			});
			hints.push("Enter confirm".to_owned());
			hints.push("Esc cancel".to_owned());
		}
		Question::Text { echo } => {
			gap(&mut out);
			let shown = if *echo {
				clean(&form.entered, false)
			} else {
				"\u{2022}".repeat(form.entered.chars().count())
			};
			let mut line = styled(frame, ">");
			line.push(" ")
				.push(tail(&shown, inner - 3))
				.push_styled(REVERSE, " ");
			out.push(line);
			hints.push("Enter confirm".to_owned());
			hints.push("^U clear".to_owned());
			hints.push("Esc cancel".to_owned());
		}
		Question::Message { .. } => hints.push("Enter close".to_owned()),
	}
	hints.push("^C stop".to_owned());

	gap(&mut out);
	out.push(styled(DIM, &cut(&hints.join("  \u{00b7}  "), inner)));
	out
}

#[cfg(test)]
mod tests {
	use goodlog_terminal::text::width;
	use goodlog_terminal::{Key, Line, Size};

	use super::render;
	use crate::{Form, Prompt, Question};

	fn plain(form: &Form, cols: usize, rows: usize) -> Option<Vec<String>> {
		let lines = render(form, Size { cols, rows }, true)?;
		Some(lines.iter().map(unstyled).collect())
	}

	fn unstyled(line: &Line) -> String {
		goodlog_terminal::text::plain(line.styled())
	}

	#[test]
	fn shows_every_part() {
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
		assert_eq!(
			plain(&form, 60, 40).expect("fits")[1..],
			[
				" ssh host: a  \u{203a}  gpg",
				" Sign",
				" Allow it?",
				"",
				" Key          a@b",
				" Fingerprint  A1B2",
				"",
				"   No",
				" > Yes",
				"",
				" \u{2191}\u{2193} select  \u{00b7}  Enter confirm  \u{00b7}  Esc cancel  \u{00b7}  ^C stop",
			]
		);
	}

	#[test]
	fn a_password_is_never_drawn() {
		let mut form = Form::new(&Prompt::default(), Question::Text { echo: false });
		form.press(Key::Text("hunter2".to_owned()));
		let lines = plain(&form, 60, 40).expect("fits").join("\n");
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
			source: vec![],
		};
		let variants = (0..30).map(|i| i.to_string().repeat(90)).collect();
		let form = Form::new(&prompt, Question::Choice(variants));
		for cols in 20..130 {
			for rows in 1..60 {
				let Some(lines) = render(&form, Size { cols, rows }, true) else {
					continue;
				};
				assert!(lines.len() <= rows);
				for line in lines {
					assert_eq!(line.width(), width(&unstyled(&line)));
					assert!(line.width() <= cols, "{cols}: {line:?}");
				}
			}
		}
		assert!(plain(&form, 80, 10).is_none());
	}
}
