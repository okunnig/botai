use std::num::NonZeroU16;
use vt100::Parser;

/// Device Status Report queries and their replies.
///
/// The cursor reports claim the home position: ConPTY only needs *an* answer to unblock, and
/// the child's own cursor is not tracked here.
const DSR_QUERIES: [(&[u8], &[u8]); 3] = [
    (b"\x1b[6n", b"\x1b[1;1R"),     // CPR
    (b"\x1b[?6n", b"\x1b[?1;1;1R"), // DECXCPR
    (b"\x1b[5n", b"\x1b[0n"),       // status: no malfunction
];

/// Answers Device Status Report queries from a child process.
///
/// ConPTY writes `ESC[6n` on startup and blocks until it is answered, so an unanswered
/// session never produces output at all.
#[derive(Debug, Default)]
pub struct DsrResponder {
    /// Trailing bytes of the last chunk that may be a query split across reads.
    pending: Vec<u8>,
}

impl DsrResponder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the bytes to write back for any query in `bytes`.
    pub fn responses(&mut self, bytes: &[u8]) -> Vec<u8> {
        // Avoid copying the chunk in the overwhelmingly common case of no carried-over tail.
        if self.pending.is_empty() {
            self.scan(bytes)
        } else {
            let mut scan = std::mem::take(&mut self.pending);
            scan.extend_from_slice(bytes);
            self.scan(&scan)
        }
    }

    fn scan(&mut self, scan: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < scan.len() {
            if scan[i] != 0x1b {
                i += 1;
                continue;
            }
            let rest = &scan[i..];
            match DSR_QUERIES.iter().find(|(q, _)| rest.starts_with(q)) {
                Some((query, reply)) => {
                    out.extend_from_slice(reply);
                    i += query.len();
                }
                // A truncated query at the very end is held for the next read. Only the
                // unconsumed tail is carried, so an answered query is never replayed.
                None if DSR_QUERIES.iter().any(|(q, _)| q.starts_with(rest)) => {
                    self.pending = rest.to_vec();
                    return out;
                }
                None => i += 1,
            }
        }
        out
    }
}

/// Information about a single character cell in the virtual terminal grid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VtCell {
    /// Character or grapheme cluster in this cell.
    pub text: String,
    /// Foreground color.
    pub fg: Option<vt100::Color>,
    /// Background color.
    pub bg: Option<vt100::Color>,
    /// Whether bold styling is enabled.
    pub bold: bool,
    /// Whether dim / faint styling is enabled.
    pub dim: bool,
    /// Whether italic styling is enabled.
    pub italic: bool,
    /// Whether underline styling is enabled.
    pub underline: bool,
    /// Whether inverse / reverse video is enabled.
    pub inverse: bool,
}

/// Clamps a terminal dimension (`cols` or `rows`) to at least `1` for `vt100` `NonZeroU16` invariants.
fn clamp_dim(dim: u16) -> NonZeroU16 {
    NonZeroU16::new(dim).unwrap_or(NonZeroU16::MIN)
}

/// A clipboard write requested by a child process with OSC 52 (`ESC ] 52 ; <ty> ; <base64> BEL`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardWrite {
    /// Selection targets (e.g. `c` for clipboard, `p` for primary); empty means the default.
    pub selection: Vec<u8>,
    /// Base64-encoded payload, exactly as the child sent it.
    pub data: Vec<u8>,
}

impl ClipboardWrite {
    /// Encodes the request as a BEL-terminated OSC 52 sequence for the host terminal.
    ///
    /// An empty selection is written as `c` (the system clipboard), which is what the empty
    /// selector means and what Windows terminals understand.
    pub fn to_osc52(&self) -> Vec<u8> {
        let selection: &[u8] = if self.selection.is_empty() {
            b"c"
        } else {
            &self.selection
        };
        let mut out = Vec::with_capacity(self.data.len() + selection.len() + 6);
        out.extend_from_slice(b"\x1b]52;");
        out.extend_from_slice(selection);
        out.push(b';');
        out.extend_from_slice(&self.data);
        out.push(0x07);
        out
    }
}

/// `vt100` callbacks that collect child requests meant for the host terminal.
///
/// Only OSC 52 clipboard *writes* are collected. Clipboard *reads* (`ESC ] 52 ; c ; ?`) are
/// deliberately ignored: answering them would let any child process read the user's clipboard.
/// `vt100` only reports a write when the selector and payload are restricted to the selection
/// and base64 alphabets, so the bytes are safe to re-emit verbatim.
#[derive(Debug, Default)]
pub struct HostPassthrough {
    clipboard: Vec<ClipboardWrite>,
}

impl vt100::Callbacks for HostPassthrough {
    fn copy_to_clipboard(&mut self, _: &mut vt100::Screen, ty: &[u8], data: &[u8]) {
        tracing::debug!(
            selection_len = ty.len(),
            data_len = data.len(),
            "captured OSC 52 clipboard write"
        );
        self.clipboard.push(ClipboardWrite {
            selection: ty.to_vec(),
            data: data.to_vec(),
        });
    }
}

/// An in-memory virtual terminal screen backed by a VT100 / ANSI escape sequence parser.
pub struct VtScreen {
    parser: Parser<HostPassthrough>,
}

impl VtScreen {
    /// Default scrollback buffer length (in lines).
    pub const DEFAULT_SCROLLBACK: usize = 1000;

    /// Creates a new virtual screen with the specified column and row dimensions (clamping `0` to `1`).
    pub fn new(cols: u16, rows: u16) -> Self {
        Self::with_scrollback(cols, rows, Self::DEFAULT_SCROLLBACK)
    }

    /// Creates a new virtual screen with custom scrollback history length (clamping `0` dimensions to `1`).
    pub fn with_scrollback(cols: u16, rows: u16, scrollback: usize) -> Self {
        Self {
            parser: Parser::new_with_callbacks(
                clamp_dim(rows),
                clamp_dim(cols),
                scrollback,
                HostPassthrough::default(),
            ),
        }
    }

    /// Feeds raw terminal output bytes (including ANSI escape codes) into the virtual terminal parser.
    pub fn process(&mut self, bytes: &[u8]) {
        self.parser.process(bytes);
    }

    /// Drains the OSC 52 clipboard writes collected since the last call, oldest first.
    pub fn take_clipboard_requests(&mut self) -> Vec<ClipboardWrite> {
        std::mem::take(&mut self.parser.callbacks_mut().clipboard)
    }

    /// Resizes the virtual terminal grid to the new column and row dimensions.
    ///
    /// Ignores zero-width or zero-height requests as a safe no-op.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        let (Some(rows), Some(cols)) = (NonZeroU16::new(rows), NonZeroU16::new(cols)) else {
            return;
        };
        self.parser.set_size(rows, cols);
    }

    /// Returns the plain text contents of the screen grid, with trailing whitespace trimmed per row.
    pub fn contents(&self) -> String {
        self.parser.screen().contents()
    }

    /// Returns formatted contents including ANSI formatting sequences.
    pub fn contents_formatted(&self) -> String {
        self.parser.screen().contents_formatted()
    }

    /// Returns the current cursor position as `(col, row)` (0-indexed).
    pub fn cursor_position(&self) -> (u16, u16) {
        let (row, col) = self.parser.screen().cursor_position();
        (col, row)
    }

    /// Returns whether the cursor is hidden.
    pub fn hide_cursor(&self) -> bool {
        self.parser.screen().hide_cursor()
    }

    /// Returns the screen dimensions as `(cols, rows)`.
    pub fn size(&self) -> (u16, u16) {
        let (rows, cols) = self.parser.screen().size();
        (cols.get(), rows.get())
    }

    /// Returns the number of columns in the screen grid.
    pub fn cols(&self) -> u16 {
        self.parser.screen().size().1.get()
    }

    /// Returns the number of rows in the screen grid.
    pub fn rows(&self) -> u16 {
        self.parser.screen().size().0.get()
    }

    /// Returns a reference to the underlying `vt100::Screen` for zero-allocation rendering and inspection.
    pub fn screen(&self) -> &vt100::Screen {
        self.parser.screen()
    }

    /// Inspects a specific cell at `(col, row)`.
    pub fn cell(&self, col: u16, row: u16) -> Option<VtCell> {
        let cell = self.parser.screen().cell(row, col)?;
        let fg = match cell.fgcolor() {
            vt100::Color::Default => None,
            other => Some(other),
        };
        let bg = match cell.bgcolor() {
            vt100::Color::Default => None,
            other => Some(other),
        };

        Some(VtCell {
            text: cell.contents().to_string(),
            fg,
            bg,
            bold: cell.bold(),
            dim: cell.dim(),
            italic: cell.italic(),
            underline: cell.underline(),
            inverse: cell.inverse(),
        })
    }

    /// Returns the current mouse protocol mode configured by the terminal client.
    pub fn mouse_protocol_mode(&self) -> vt100::MouseProtocolMode {
        self.parser.screen().mouse_protocol_mode()
    }

    /// Returns the current mouse protocol encoding configured by the terminal client.
    pub fn mouse_protocol_encoding(&self) -> vt100::MouseProtocolEncoding {
        self.parser.screen().mouse_protocol_encoding()
    }

    /// Returns whether the child application has enabled mouse reporting.
    pub fn is_mouse_mode_enabled(&self) -> bool {
        self.parser.screen().mouse_protocol_mode() != vt100::MouseProtocolMode::None
    }

    /// Returns the current scrollback line offset.
    pub fn scrollback(&self) -> usize {
        self.parser.screen().scrollback()
    }

    /// Sets the scrollback line offset.
    pub fn set_scrollback(&mut self, lines: usize) {
        self.parser.screen_mut().set_scrollback(lines);
    }

    /// Scrolls the virtual screen scrollback view up (older lines).
    pub fn scroll_up(&mut self, lines: usize) {
        let current = self.parser.screen().scrollback();
        self.parser
            .screen_mut()
            .set_scrollback(current.saturating_add(lines));
    }

    /// Scrolls the virtual screen scrollback view down (newer lines towards live view).
    pub fn scroll_down(&mut self, lines: usize) {
        let current = self.parser.screen().scrollback();
        self.parser
            .screen_mut()
            .set_scrollback(current.saturating_sub(lines));
    }

    /// Resets the scrollback view back to live output (offset 0).
    pub fn reset_scrollback(&mut self) {
        if self.parser.screen().scrollback() != 0 {
            self.parser.screen_mut().set_scrollback(0);
        }
    }

    /// Returns a reference to the underlying `vt100::Parser`.
    pub fn parser(&self) -> &Parser<HostPassthrough> {
        &self.parser
    }

    /// Returns a mutable reference to the underlying `vt100::Parser`.
    pub fn parser_mut(&mut self) -> &mut Parser<HostPassthrough> {
        &mut self.parser
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_vt_screen_creation_and_dimensions() {
        let screen = VtScreen::new(80, 24);
        assert_eq!(screen.size(), (80, 24));
        assert_eq!(screen.cols(), 80);
        assert_eq!(screen.rows(), 24);
        assert_eq!(screen.cursor_position(), (0, 0));
    }

    #[test]
    fn test_vt_screen_process_and_contents() {
        let mut screen = VtScreen::new(80, 24);
        screen.process(b"Hello, botai virtual terminal!\r\nLine 2");
        let text = screen.contents();
        assert!(text.contains("Hello, botai virtual terminal!"));
        assert!(text.contains("Line 2"));
    }

    #[test]
    fn test_vt_screen_formatting_and_colors() {
        let mut screen = VtScreen::new(80, 24);
        // \x1b[1;31m -> Bold Red, \x1b[0m -> Reset
        screen.process(b"\x1b[1;31mBoldRed\x1b[0m");

        let formatted = screen.contents_formatted();
        assert!(!formatted.is_empty());

        let cell = screen.cell(0, 0).expect("Expected cell at 0,0");
        assert_eq!(cell.text, "B");
        assert!(cell.bold);
        assert_eq!(cell.fg, Some(vt100::Color::Idx(1)));
    }

    #[test]
    fn test_vt_screen_dim_attribute() {
        let mut screen = VtScreen::new(80, 24);
        screen.process(b"\x1b[2mD\x1b[0mP");

        let dim_cell = screen.cell(0, 0).expect("Expected cell at 0,0");
        assert_eq!(dim_cell.text, "D");
        assert!(dim_cell.dim);
        assert!(!dim_cell.bold);

        let plain_cell = screen.cell(1, 0).expect("Expected cell at 1,0");
        assert_eq!(plain_cell.text, "P");
        assert!(!plain_cell.dim);
    }

    #[test]
    fn test_vt_screen_resize() {
        let mut screen = VtScreen::new(80, 24);
        assert_eq!(screen.size(), (80, 24));

        screen.resize(120, 40);
        assert_eq!(screen.size(), (120, 40));
        assert_eq!(screen.cols(), 120);
        assert_eq!(screen.rows(), 40);
    }

    #[test]
    fn test_vt_screen_reference() {
        let mut screen = VtScreen::new(80, 24);
        screen.process(b"ZeroAlloc");
        let vt100_screen = screen.screen();
        assert_eq!(
            vt100_screen.size(),
            (
                NonZeroU16::new(24).expect("24 is non-zero"),
                NonZeroU16::new(80).expect("80 is non-zero"),
            )
        );
        let cell = vt100_screen.cell(0, 0).expect("Expected cell at 0,0");
        assert_eq!(cell.contents(), "Z");
    }

    #[test]
    fn test_vt_screen_zero_dimension_construction_clamps_to_one() {
        let s00 = VtScreen::new(0, 0);
        assert_eq!(s00.size(), (1, 1));
        assert_eq!(s00.cols(), 1);
        assert_eq!(s00.rows(), 1);

        let s0_24 = VtScreen::new(0, 24);
        assert_eq!(s0_24.size(), (1, 24));
        assert_eq!(s0_24.cols(), 1);
        assert_eq!(s0_24.rows(), 24);

        let s80_0 = VtScreen::new(80, 0);
        assert_eq!(s80_0.size(), (80, 1));
        assert_eq!(s80_0.cols(), 80);
        assert_eq!(s80_0.rows(), 1);

        let mut s_sb = VtScreen::with_scrollback(0, 0, 10);
        assert_eq!(s_sb.size(), (1, 1));
        s_sb.process(b"A");
        assert_eq!(s_sb.contents(), "A");
    }

    #[test]
    fn test_vt_screen_zero_dimension_resize_is_noop() {
        let mut screen = VtScreen::new(80, 24);
        screen.process(b"Preserved output");

        screen.resize(0, 24);
        assert_eq!(screen.size(), (80, 24));
        assert!(screen.contents().contains("Preserved output"));

        screen.resize(80, 0);
        assert_eq!(screen.size(), (80, 24));
        assert!(screen.contents().contains("Preserved output"));

        screen.resize(0, 0);
        assert_eq!(screen.size(), (80, 24));
        assert!(screen.contents().contains("Preserved output"));
    }

    #[test]
    fn test_vt_screen_contents_formatted_contains_ansi_styling_and_text() {
        let mut screen = VtScreen::new(80, 24);
        screen.process(b"\x1b[1;31mBoldRed\x1b[0m Plain");

        let formatted: String = screen.contents_formatted();
        assert!(!formatted.is_empty());
        assert!(
            formatted.contains("\x1b["),
            "Expected ANSI CSI sequence in formatted output: {formatted:?}"
        );
        assert!(
            formatted.contains("31"),
            "Expected red foreground SGR parameter in formatted output: {formatted:?}"
        );
        assert!(
            formatted.contains("BoldRed"),
            "Expected styled text in formatted output: {formatted:?}"
        );
        assert!(
            formatted.contains("Plain"),
            "Expected plain text in formatted output: {formatted:?}"
        );
    }

    #[test]
    fn test_vt_screen_resize_preserves_scrollback_and_grid_integrity() {
        let mut screen = VtScreen::with_scrollback(80, 10, 100);
        for i in 1..10 {
            screen.process(format!("Line {i}\r\n").as_bytes());
        }
        screen.process(b"Line 10");

        assert!(screen.contents().contains("Line 1"));
        assert!(screen.contents().contains("Line 10"));

        // Shrink height: top rows should move into scrollback while bottom stays visible.
        screen.resize(80, 5);
        assert_eq!(screen.size(), (80, 5));
        let shrunk = screen.contents();
        assert!(shrunk.contains("Line 6"), "shrunk view: {shrunk:?}");
        assert!(shrunk.contains("Line 10"), "shrunk view: {shrunk:?}");
        assert!(!shrunk.contains("Line 1\n"), "shrunk view: {shrunk:?}");

        screen.scroll_up(5);
        assert_eq!(screen.scrollback(), 5);
        assert!(screen.contents().contains("Line 1"));
        screen.reset_scrollback();
        assert_eq!(screen.scrollback(), 0);

        // Grow height back: scrollback rows are pulled back into the active grid.
        screen.resize(80, 10);
        assert_eq!(screen.size(), (80, 10));
        let grown = screen.contents();
        assert!(grown.contains("Line 1"), "grown view: {grown:?}");
        assert!(grown.contains("Line 10"), "grown view: {grown:?}");

        // Grow beyond original height: grid stays intact without losing rows.
        screen.resize(80, 15);
        assert_eq!(screen.size(), (80, 15));
        let taller = screen.contents();
        assert!(taller.contains("Line 1"), "taller view: {taller:?}");
        assert!(taller.contains("Line 10"), "taller view: {taller:?}");
    }

    #[test]
    fn test_vt_cell_struct_construction() {
        let cell = VtCell {
            text: "A".to_string(),
            fg: Some(vt100::Color::Idx(1)),
            bg: None,
            bold: true,
            dim: false,
            italic: false,
            underline: false,
            inverse: false,
        };
        assert_eq!(cell.text, "A");
        assert!(cell.bold);
        assert!(!cell.italic);
        assert_eq!(cell.fg, Some(vt100::Color::Idx(1)));
    }

    #[test]
    fn test_vt_screen_cursor_position_and_hide_cursor() {
        let mut screen = VtScreen::new(80, 24);
        assert_eq!(screen.cursor_position(), (0, 0));
        assert!(
            !screen.hide_cursor(),
            "Default cursor should be visible (hide_cursor = false)"
        );

        // Hide cursor ANSI escape: \x1b[?25l
        screen.process(b"\x1b[?25l");
        assert!(
            screen.hide_cursor(),
            "Cursor should now be hidden (hide_cursor = true)"
        );

        // Show cursor ANSI escape: \x1b[?25h
        screen.process(b"\x1b[?25h");
        assert!(
            !screen.hide_cursor(),
            "Cursor should now be visible (hide_cursor = false)"
        );

        // Move cursor: \x1b[10;15H (1-indexed row 10, col 15 -> 0-indexed col 14, row 9)
        screen.process(b"\x1b[10;15H");
        assert_eq!(screen.cursor_position(), (14, 9));
    }

    #[test]
    fn test_vt_screen_scrollback_and_mouse_mode() {
        let mut screen = VtScreen::new(80, 5);
        assert_eq!(screen.scrollback(), 0);
        assert!(!screen.is_mouse_mode_enabled());

        // Fill with lines to create scrollback
        for i in 1..=20 {
            screen.process(format!("Line {}\r\n", i).as_bytes());
        }

        screen.scroll_up(5);
        assert_eq!(screen.scrollback(), 5);

        screen.scroll_up(10);
        assert_eq!(screen.scrollback(), 15);

        screen.scroll_down(5);
        assert_eq!(screen.scrollback(), 10);

        screen.reset_scrollback();
        assert_eq!(screen.scrollback(), 0);

        // Enable mouse tracking: \x1b[?1000h (SET_VT200_MOUSE)
        screen.process(b"\x1b[?1000h");
        assert!(screen.is_mouse_mode_enabled());

        // Disable mouse tracking: \x1b[?1000l
        screen.process(b"\x1b[?1000l");
        assert!(!screen.is_mouse_mode_enabled());
    }

    #[test]
    fn test_dsr_responder_answers_each_known_query() {
        let mut dsr = DsrResponder::new();
        // The query ConPTY emits at startup, and the two other status requests.
        assert_eq!(dsr.responses(b"\x1b[6n"), b"\x1b[1;1R".to_vec());
        assert_eq!(dsr.responses(b"\x1b[?6n"), b"\x1b[?1;1;1R".to_vec());
        assert_eq!(dsr.responses(b"\x1b[5n"), b"\x1b[0n".to_vec());
    }

    #[test]
    fn test_dsr_responder_ignores_plain_output_and_other_escapes() {
        // Writing stray bytes back would corrupt the child's input.
        let mut dsr = DsrResponder::new();
        assert!(dsr.responses(b"hello world\r\n").is_empty());
        assert!(dsr.responses(b"\x1b[1;31mred\x1b[0m").is_empty());
        assert!(dsr.responses(b"\x1b[?1000h").is_empty());
    }

    #[test]
    fn test_dsr_responder_reassembles_query_split_across_reads() {
        let mut dsr = DsrResponder::new();
        assert!(dsr.responses(b"some output\x1b[").is_empty());
        assert_eq!(dsr.responses(b"6n"), b"\x1b[1;1R".to_vec());
    }

    #[test]
    fn test_dsr_responder_does_not_replay_an_answered_query() {
        let mut dsr = DsrResponder::new();
        // A chunk ending exactly on a complete query must consume it, not carry it over.
        assert_eq!(dsr.responses(b"out\x1b[6n"), b"\x1b[1;1R".to_vec());
        assert!(dsr.responses(b"more output").is_empty());
    }

    #[test]
    fn test_osc52_copy_with_bel_terminator_is_captured() {
        let mut screen = VtScreen::new(80, 24);
        screen.process(b"\x1b]52;c;aGVsbG8=\x07");
        let requests = screen.take_clipboard_requests();
        assert_eq!(
            requests,
            vec![ClipboardWrite {
                selection: b"c".to_vec(),
                data: b"aGVsbG8=".to_vec(),
            }]
        );
        assert_eq!(requests[0].to_osc52(), b"\x1b]52;c;aGVsbG8=\x07".to_vec());
    }

    #[test]
    fn test_osc52_copy_with_st_terminator_is_captured() {
        let mut screen = VtScreen::new(80, 24);
        screen.process(b"\x1b]52;p;d29ybGQ=\x1b\\");
        let requests = screen.take_clipboard_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].to_osc52(), b"\x1b]52;p;d29ybGQ=\x07".to_vec());
    }

    #[test]
    fn test_osc52_copy_with_empty_selector_defaults_to_clipboard() {
        let mut screen = VtScreen::new(80, 24);
        screen.process(b"\x1b]52;;aGk=\x07");
        let requests = screen.take_clipboard_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].to_osc52(), b"\x1b]52;c;aGk=\x07".to_vec());
    }

    #[test]
    fn test_osc52_copy_split_across_process_calls_is_captured() {
        let mut screen = VtScreen::new(80, 24);
        screen.process(b"before\x1b]52;c;aGVs");
        assert!(screen.take_clipboard_requests().is_empty());
        screen.process(b"bG8=\x07after");
        let requests = screen.take_clipboard_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].data, b"aGVsbG8=".to_vec());
    }

    #[test]
    fn test_take_clipboard_requests_drains_queue() {
        let mut screen = VtScreen::new(80, 24);
        screen.process(b"\x1b]52;c;YQ==\x07\x1b]52;c;Yg==\x07");
        assert_eq!(screen.take_clipboard_requests().len(), 2);
        assert!(screen.take_clipboard_requests().is_empty());
    }

    #[test]
    fn test_osc52_query_is_not_captured() {
        // Reading the host clipboard on behalf of a child is deliberately unsupported.
        let mut screen = VtScreen::new(80, 24);
        screen.process(b"\x1b]52;c;?\x07");
        assert!(screen.take_clipboard_requests().is_empty());
    }

    #[test]
    fn test_plain_output_produces_no_clipboard_requests() {
        let mut screen = VtScreen::new(80, 24);
        screen.process(b"hello\r\n\x1b[1;31mred\x1b[0m\x1b]2;title\x07");
        assert!(screen.take_clipboard_requests().is_empty());
    }

    #[test]
    fn test_osc52_does_not_affect_screen_contents() {
        let mut screen = VtScreen::new(80, 24);
        screen.process(b"left\x1b]52;c;aGVsbG8=\x07right");
        assert_eq!(screen.contents(), "leftright");
        assert_eq!(screen.cursor_position(), (9, 0));
    }
}
