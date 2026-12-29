//! Conservative terminal capability detection and renderer-profile mapping.
//!
//! This module decides whether interactive control is safe, selects color
//! depth from the terminal's negotiated environment, and translates that
//! profile for the render-only backend. SSH transport is deliberately not a
//! color-depth signal.
//!
//! Native Windows consoles do not export `TERM`. There, console handles with
//! virtual-terminal output processing are the negotiated contract, Windows
//! Terminal is identified by `WT_SESSION`, and a `TERM` exported by an
//! MSYS/Cygwin shell is trusted only over real console handles. Rex identifies
//! a direct pane with `REX_BLOCK`; its Windows server does not export the
//! `REX_SESSION` that its Unix servers add.
#![allow(missing_docs)]

use std::ffi::OsStr;
use std::io::IsTerminal;

use sexy_tui_rs::{
    ColorDepth as SexyColorDepth, SupportLevel as SexySupportLevel,
    TerminalCapabilities as SexyTerminalCapabilities, TerminalSize as SexyTerminalSize,
};

/// ANSI colour policy. Structural glyph and cursor capabilities are detected
/// separately, so forcing colour never forces an alternate-screen TUI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColorMode {
    #[default]
    Auto,
    Always,
    Never,
}

impl ColorMode {
    pub fn parse(value: &str) -> anyhow::Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "always" | "on" => Ok(Self::Always),
            "never" | "off" => Ok(Self::Never),
            _ => anyhow::bail!("invalid colour mode {value:?}; use auto, always, or never"),
        }
    }
}

/// Colour precision that can be emitted without changing the information
/// architecture. `None` also suppresses non-colour SGR attributes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorDepth {
    None,
    Ansi16,
    Ansi256,
    TrueColor,
}

/// Capabilities selected before any terminal control sequence is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalCapabilities {
    /// Safe to enter raw mode and use differential cursor rendering.
    pub interactive: bool,
    /// Safe Unicode is expected to render as single-cell glyphs.
    pub unicode: bool,
    /// Selected foreground-colour precision.
    pub color: ColorDepth,
    /// Optional italic SGR is likely to work.
    pub italics: bool,
    /// OSC 8 links are supported by the detected terminal family. Markdown
    /// destinations remain visible text when this is false.
    pub hyperlinks: bool,
    /// Cursor-rewritten animation is allowed. octet's elapsed clock does not
    /// depend on this flag for comprehension.
    pub animation: bool,
    /// A direct Rex pane, whose Kitty graphics query was verified separately.
    pub rex: bool,
}

#[derive(Clone, Debug)]
struct CapabilityProbe {
    stdin_tty: bool,
    stdout_tty: bool,
    term: Option<String>,
    term_program: Option<String>,
    rex: bool,
    multiplexed: bool,
    colorterm: Option<String>,
    locale: Option<String>,
    no_color: bool,
    explicit_plain: bool,
    /// Native Windows console facts; `None` on other platforms, where TERM is
    /// the negotiated terminal contract.
    windows: Option<WindowsConsole>,
}

/// Native Windows console facts observed before any control sequence.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct WindowsConsole {
    /// Standard input is a console handle that delivers input records.
    input_console: bool,
    /// Standard output is a console handle with VT processing enabled.
    output_vt: bool,
    /// Windows Terminal hosts the console (`WT_SESSION` is present).
    windows_terminal: bool,
}

#[cfg(windows)]
fn windows_console() -> Option<WindowsConsole> {
    let console = super::windows_console::probe();
    Some(WindowsConsole {
        input_console: console.input_console,
        output_vt: console.output_vt,
        windows_terminal: std::env::var_os("WT_SESSION").is_some_and(|value| !value.is_empty()),
    })
}

#[cfg(not(windows))]
fn windows_console() -> Option<WindowsConsole> {
    None
}

/// Whether this process runs inside a Rex block.
///
/// Rex exports `REX_BLOCK` in every block on every platform, so a nonempty
/// value is the pane identity. Its Windows server does not export
/// `REX_SESSION`, and requiring that session identity silently turned Rex's
/// verified Kitty images into the text fallback there.
fn rex_block(block: Option<&OsStr>) -> bool {
    block.is_some_and(|value| !value.is_empty())
}

fn known_terminal(term: &str) -> bool {
    [
        "xterm",
        "screen",
        "tmux",
        "rxvt",
        "vt",
        "ansi",
        "linux",
        "cygwin",
        "cons",
        "eterm",
        "konsole",
        "gnome",
        "putty",
        "st",
        // Tern's terminfo name. The frontend gate must admit this before
        // TERM_PROGRAM=tern can negotiate TSP or use its ANSI fallback.
        "stencil-term",
        "alacritty",
        "kitty",
        "foot",
        "wezterm",
        "ghostty",
        "contour",
        "rio",
        "mlterm",
        "terminator",
        "fbterm",
        "iterm",
    ]
    .iter()
    .any(|family| {
        term == *family
            || term.strip_prefix(family).is_some_and(|suffix| {
                suffix.chars().next().is_some_and(|character| {
                    matches!(character, '-' | '_') || character.is_ascii_digit()
                })
            })
    })
}

impl TerminalCapabilities {
    /// The terminal as the user configured it.
    pub fn for_config(config: &crate::config::Config) -> Self {
        Self::detect(config.color, config.plain).with_motion(!config.reduce_motion)
    }

    /// Without motion everything keeps its colour and shape but stays still.
    pub(crate) fn with_motion(mut self, motion: bool) -> Self {
        self.animation &= motion;
        self
    }

    /// Detect the frontend tier. Unknown, dumb, redirected, and explicitly
    /// plain environments never enter alternate-screen mode.
    pub fn detect(color_mode: ColorMode, explicit_plain: bool) -> Self {
        let locale = std::env::var("LC_ALL")
            .ok()
            .filter(|value| !value.is_empty())
            .or_else(|| {
                std::env::var("LC_CTYPE")
                    .ok()
                    .filter(|value| !value.is_empty())
            })
            .or_else(|| std::env::var("LANG").ok().filter(|value| !value.is_empty()));
        Self::from_probe(
            color_mode,
            CapabilityProbe {
                stdin_tty: std::io::stdin().is_terminal(),
                stdout_tty: std::io::stdout().is_terminal(),
                term: std::env::var("TERM").ok().filter(|value| !value.is_empty()),
                term_program: std::env::var("TERM_PROGRAM")
                    .ok()
                    .filter(|value| !value.is_empty()),
                rex: rex_block(std::env::var_os("REX_BLOCK").as_deref()),
                multiplexed: ["TMUX", "STY"]
                    .iter()
                    .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
                    || std::env::var_os("CMUX_SOCKET_PATH").is_some(),
                colorterm: std::env::var("COLORTERM")
                    .ok()
                    .filter(|value| !value.is_empty()),
                locale,
                no_color: std::env::var_os("NO_COLOR").is_some(),
                explicit_plain,
                windows: windows_console(),
            },
        )
    }

    fn from_probe(color_mode: ColorMode, probe: CapabilityProbe) -> Self {
        let term = probe
            .term
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let rex_direct = probe.rex
            && probe
                .term_program
                .as_deref()
                .is_some_and(|program| program.eq_ignore_ascii_case("rex"))
            && !probe.multiplexed
            && !term.starts_with("tmux")
            && !term.starts_with("screen");
        let truecolor_announced = probe.colorterm.as_deref().is_some_and(|value| {
            value.eq_ignore_ascii_case("truecolor") || value.eq_ignore_ascii_case("24bit")
        });
        let (known, console_input, windows_terminal, windows_default_term) = match probe.windows {
            None => (known_terminal(&term), true, false, false),
            Some(console) => {
                // A Windows console never exports TERM; VT output processing
                // is the contract. An exported TERM (Git Bash, MSYS2, Cygwin)
                // still needs a VT console output handle: mintty's pty pipes
                // look like terminals but cannot be driven as a console.
                let default_term = term.is_empty();
                let known = console.output_vt && (default_term || known_terminal(&term));
                // Emulators hosting ConPTY announce themselves the way Windows
                // Terminal does with WT_SESSION: Alacritty and WezTerm export
                // COLORTERM, and WezTerm, Tern, VS Code and mintty set
                // TERM_PROGRAM. A bare conhost window exports neither.
                let emulator = console.windows_terminal
                    || truecolor_announced
                    || probe
                        .term_program
                        .as_deref()
                        .is_some_and(|program| !program.is_empty());
                (
                    known,
                    console.input_console,
                    known && emulator,
                    known && default_term,
                )
            }
        };
        let interactive =
            probe.stdin_tty && probe.stdout_tty && known && console_input && !probe.explicit_plain;
        // Windows console output is written as UTF-16, so the locale does not
        // decide encoding there. Windows Terminal and the other emulators that
        // announce themselves render the renderer's glyph set; a plain conhost
        // font may not, so it keeps the ASCII profile unless the shell exported
        // a UTF-8 locale.
        let unicode = !probe.explicit_plain
            && known
            && (windows_terminal
                || probe.locale.as_deref().is_some_and(|locale| {
                    let locale = locale.to_ascii_lowercase();
                    locale.contains("utf-8") || locale.contains("utf8")
                }));

        // SSH transports the remote process's terminal environment. It is not
        // itself a colour capability boundary: TERM/COLORTERM remain the
        // authoritative negotiated values, just as they are locally.
        let ansi_allowed = !probe.no_color
            && term != "dumb"
            && !probe.explicit_plain
            && match color_mode {
                ColorMode::Auto => probe.stdout_tty && known,
                ColorMode::Always => true,
                ColorMode::Never => false,
            };
        let color = if !ansi_allowed {
            ColorDepth::None
        } else if truecolor_announced
            || term.contains("ghostty")
            || term.contains("kitty")
            || term.contains("wezterm")
            || windows_terminal
        {
            ColorDepth::TrueColor
        } else if term.contains("256color") || windows_default_term {
            // A VT-enabled Windows console with no TERM supports the xterm
            // 256-colour palette; truecolour is left to an explicit signal.
            ColorDepth::Ansi256
        } else {
            ColorDepth::Ansi16
        };

        // Windows Terminal renders SGR italics and OSC 8 hyperlinks. A plain
        // conhost window does neither, so it keeps the conservative profile.
        let rich_terminal = term.contains("ghostty")
            || term.contains("kitty")
            || term.contains("wezterm")
            || windows_terminal
            || probe.term_program.as_deref().is_some_and(|program| {
                program == "iTerm.app" || program == "WezTerm" || program == "ghostty"
            });
        // Apple Terminal supports SGR italics even though it is not an OSC 8
        // hyperlink target. Keep the capabilities separate: otherwise the
        // rich renderer's italic fallback becomes underline, making every
        // thinking row look like a link.
        let apple_terminal = probe.term_program.as_deref().is_some_and(|program| {
            matches!(
                program.to_ascii_lowercase().as_str(),
                "apple_terminal" | "apple terminal"
            )
        });
        Self {
            interactive,
            unicode,
            color,
            italics: interactive
                && (rich_terminal || apple_terminal || rex_direct)
                && color != ColorDepth::None,
            hyperlinks: interactive && rich_terminal,
            // A colourless terminal still gets the complete static splash;
            // cursor animation would only redraw identical bytes at 60 fps.
            animation: interactive && !probe.explicit_plain && color != ColorDepth::None,
            rex: rex_direct && interactive,
        }
    }

    #[cfg(test)]
    pub fn test(interactive: bool, unicode: bool, color: ColorDepth) -> Self {
        Self {
            interactive,
            unicode,
            color,
            italics: interactive && color == ColorDepth::TrueColor,
            hyperlinks: interactive && color == ColorDepth::TrueColor,
            animation: interactive && color != ColorDepth::None,
            rex: false,
        }
    }
}

/// Convert octet's negotiated terminal profile into the profile consumed by
/// `sexy-tui-rs`. The synchronized-output flags are also the backend's frame
/// boundary: terminals without CSI 2026 support safely ignore the private mode.
pub(super) fn sexy_terminal_capabilities(
    capabilities: TerminalCapabilities,
    dimensions: (u16, u16),
) -> SexyTerminalCapabilities {
    if !capabilities.interactive {
        return SexyTerminalCapabilities::plain();
    }

    let color_depth = match capabilities.color {
        ColorDepth::None => SexyColorDepth::None,
        ColorDepth::Ansi16 => SexyColorDepth::Ansi16,
        ColorDepth::Ansi256 => SexyColorDepth::Ansi256,
        ColorDepth::TrueColor => SexyColorDepth::TrueColor,
    };
    let mut rendered = SexyTerminalCapabilities::interactive(color_depth, capabilities.unicode);
    rendered.italics = if capabilities.italics {
        SexySupportLevel::Supported
    } else {
        SexySupportLevel::Unsupported
    };
    rendered.hyperlinks = capabilities.hyperlinks;
    rendered.animation = capabilities.animation;
    rendered.dimensions = Some(SexyTerminalSize {
        columns: dimensions.0,
        rows: dimensions.1,
    });
    // Reuse the foundation's conservative environment hints only for image
    // protocols. octet's own interactive/plain decision above remains the
    // authority for every other frontend capability.
    let image_hints = SexyTerminalCapabilities::detect();
    // Rex reports xterm-256color on hosts without its terminfo installed, but
    // its Kitty graphics query replies OK. Name-based image detection misses it,
    // and its Windows server exports only `REX_BLOCK`, not `REX_SESSION`.
    rendered.kitty_graphics = image_hints.kitty_graphics || capabilities.rex;
    rendered.iterm2_images = image_hints.iterm2_images;
    rendered.cell_pixel_size = image_hints.cell_pixel_size;

    // sexy-tui has no end-of-frame callback other than these flags. The
    // backend uses them to batch per-line writes into one flush.
    rendered.synchronized_output = true;
    rendered.sync_output = true;
    rendered
}

#[cfg(test)]
#[path = "capabilities_tests.rs"]
mod tests;
