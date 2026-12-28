//! Shared visual tokens for logs, progress bars and prompts.
//!
//! Uses a calm charcoal-and-orange palette matching remowt and delta-docs across 24-bit TrueColor,
//! 256-color Indexed, and 16-color ANSI terminals, and emits zero escape codes under `NO_COLOR`,
//! dumb terminals or pipes.

use crate::ColorMode;

/// Resolved SGR sequences (the inner part of `\x1b[<sgr>m`) for a [`ColorMode`].
///
/// An empty string means no styling should be applied.
#[derive(Debug, Clone, Copy)]
pub struct Palette {
	pub mode: ColorMode,
	pub accent: &'static str,
	pub accent_bold: &'static str,
	pub border: &'static str,
	pub muted: &'static str,
	pub subtle: &'static str,
	pub bold: &'static str,
	pub dim: &'static str,
	pub reverse: &'static str,
	pub info: &'static str,
	pub span_name: &'static str,
	pub success: &'static str,
	pub warn: &'static str,
	pub warn_text: &'static str,
	pub error: &'static str,
	pub error_text: &'static str,
	pub track_empty: &'static str,
	pub track_filled: &'static str,
	pub track_done: &'static str,
	pub field_key: &'static str,
	pub field_eq: &'static str,
	pub field_val: &'static str,
	pub selected_bar: &'static str,
	pub selected_row: &'static str,
	pub selected_check: &'static str,
	pub btn_primary: &'static str,
	pub btn_primary_key: &'static str,
	pub btn_error: &'static str,
	pub btn_error_key: &'static str,
	pub btn_secondary: &'static str,
	pub btn_secondary_key: &'static str,
	pub placeholder: &'static str,
	pub cursor: &'static str,
}

impl Palette {
	pub const fn for_mode(mode: ColorMode) -> Self {
		match mode {
			ColorMode::TrueColor => Self::TRUE_COLOR,
			ColorMode::Ansi256 => Self::ANSI_256,
			ColorMode::Ansi16 => Self::ANSI_16,
			ColorMode::None => Self::NONE,
		}
	}

	pub const TRUE_COLOR: Self = Self {
		mode: ColorMode::TrueColor,
		accent: "38;2;249;115;22",
		accent_bold: "1;38;2;249;115;22",
		border: "38;2;86;86;98",
		muted: "38;2;156;156;168",
		subtle: "38;2;118;118;130",
		bold: "1",
		dim: "2",
		reverse: "7",
		info: "38;2;96;165;250",
		span_name: "1",
		success: "38;2;74;222;128",
		warn: "1;38;2;251;191;36",
		warn_text: "38;2;253;230;138",
		error: "1;38;2;248;113;113",
		error_text: "38;2;254;202;202",
		track_empty: "38;2;74;74;86",
		track_filled: "38;2;249;115;22",
		track_done: "38;2;74;222;128",
		field_key: "38;2;120;120;132",
		field_eq: "38;2;82;82;94",
		field_val: "38;2;212;212;220",
		selected_bar: "48;2;40;40;46;38;2;249;115;22",
		selected_row: "1;48;2;40;40;46;38;2;244;244;245",
		selected_check: "1;48;2;40;40;46;38;2;249;115;22",
		btn_primary: "1;48;2;249;115;22;38;2;18;18;20",
		btn_primary_key: "48;2;249;115;22;38;2;64;26;4",
		btn_error: "1;48;2;239;68;68;38;2;255;255;255",
		btn_error_key: "48;2;239;68;68;38;2;254;202;202",
		btn_secondary: "48;2;46;46;54;38;2;228;228;231",
		btn_secondary_key: "48;2;46;46;54;38;2;148;148;160",
		placeholder: "3;38;2;113;113;122",
		cursor: "48;2;249;115;22;38;2;18;18;20",
	};

	pub const ANSI_256: Self = Self {
		mode: ColorMode::Ansi256,
		accent: "38;5;208",
		accent_bold: "1;38;5;208",
		border: "38;5;240",
		muted: "38;5;247",
		subtle: "38;5;243",
		bold: "1",
		dim: "2",
		reverse: "7",
		info: "38;5;75",
		span_name: "1",
		success: "38;5;77",
		warn: "1;38;5;214",
		warn_text: "38;5;222",
		error: "1;38;5;203",
		error_text: "38;5;217",
		track_empty: "38;5;239",
		track_filled: "38;5;208",
		track_done: "38;5;77",
		field_key: "38;5;244",
		field_eq: "38;5;240",
		field_val: "38;5;252",
		selected_bar: "48;5;237;38;5;208",
		selected_row: "1;48;5;237;38;5;255",
		selected_check: "1;48;5;237;38;5;208",
		btn_primary: "1;48;5;208;38;5;233",
		btn_primary_key: "48;5;208;38;5;52",
		btn_error: "1;48;5;167;38;5;255",
		btn_error_key: "48;5;167;38;5;217",
		btn_secondary: "48;5;238;38;5;252",
		btn_secondary_key: "48;5;238;38;5;246",
		placeholder: "3;38;5;243",
		cursor: "48;5;208;38;5;233",
	};

	pub const ANSI_16: Self = Self {
		mode: ColorMode::Ansi16,
		accent: "33",
		accent_bold: "1;33",
		border: "90",
		muted: "2",
		subtle: "2",
		bold: "1",
		dim: "2",
		reverse: "7",
		info: "34",
		span_name: "1",
		success: "32",
		warn: "1;33",
		warn_text: "33",
		error: "1;31",
		error_text: "31",
		track_empty: "90",
		track_filled: "33",
		track_done: "32",
		field_key: "2",
		field_eq: "90",
		field_val: "",
		selected_bar: "1;33",
		selected_row: "1;7",
		selected_check: "1;33",
		// Omit bold (`1;`) with black fg (`30`) on yellow bg (`43`): BoldIsBright terminals
		// (xterm, Linux virtual console) turn `1;30` into pale gray (`90`), making "Confirm"
		// nearly unreadable against yellow. Plain `43;30` stays crisp black-on-yellow everywhere.
		btn_primary: "43;30",
		btn_primary_key: "43;30",
		btn_error: "1;41;37",
		btn_error_key: "41;37",
		btn_secondary: "7",
		btn_secondary_key: "2;7",
		placeholder: "2",
		cursor: "7",
	};

	pub const NONE: Self = Self {
		mode: ColorMode::None,
		accent: "",
		accent_bold: "",
		border: "",
		muted: "",
		subtle: "",
		bold: "",
		dim: "",
		reverse: "",
		info: "",
		span_name: "",
		success: "",
		warn: "",
		warn_text: "",
		error: "",
		error_text: "",
		track_empty: "",
		track_filled: "",
		track_done: "",
		field_key: "",
		field_eq: "",
		field_val: "",
		selected_bar: "",
		selected_row: "",
		selected_check: "",
		btn_primary: "",
		btn_primary_key: "",
		btn_error: "",
		btn_error_key: "",
		btn_secondary: "",
		btn_secondary_key: "",
		placeholder: "",
		cursor: "",
	};
}

#[cfg(test)]
mod tests {
	use super::Palette;

	#[test]
	fn ansi16_primary_button_avoids_bold_black_on_yellow() {
		let sgr: Vec<&str> = Palette::ANSI_16.btn_primary.split(';').collect();
		assert!(sgr.contains(&"43") && sgr.contains(&"30"));
		assert!(
			!sgr.contains(&"1"),
			"ANSI_16 btn_primary must not combine bold (1) with black fg (30): {}",
			Palette::ANSI_16.btn_primary
		);
	}
}
