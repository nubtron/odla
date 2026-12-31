//! The colors of the conversation: those of the logo at sunset. The status bar, notes
//! and what extensions draw use the terminal's own.

use ratatui::style::Color;

/// Marks: the prompt, the steps of the agent, what runs.
pub const GOLD: Color = Color::Rgb(255, 202, 121);
/// Bullets, and what failed.
pub const CORAL: Color = Color::Rgb(255, 133, 94);
/// Code, names of tools, and what came from elsewhere.
pub const BLUE: Color = Color::Rgb(120, 207, 213);
/// Behind what the user said, with its text and what stands back in it. All three are
/// set, so that they can be read whatever the theme.
pub const BAND: Color = Color::Rgb(45, 40, 51);
pub const SNOW: Color = Color::Rgb(255, 241, 217);
pub const HAZE: Color = Color::Rgb(154, 146, 163);
