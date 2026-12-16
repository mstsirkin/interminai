// Query filter for TERMINAL attach
//
// While a human terminal is attached, capability queries that the
// daemon's emulator answers (DA, DSR, DECRQM, ...) must not reach the
// attached terminal: it would answer them too, and the application
// would get double or conflicting responses. This scanner tracks
// escape sequences in the PTY output stream and drops exactly the
// queries the active backend answers, so the daemon stays the
// answerer.

use vte::{Params, Perform};

/// Which queries a backend answers (and thus which get filtered).
/// Derived from what each emulator actually writes back to the PTY -
/// filtering a query nobody answers would leave the application
/// hanging waiting for a response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuerySet {
    /// alacritty backend: DA1/DA2, DSR 5/6, DECRQM (public and
    /// private), text area size in chars, OSC color queries.
    /// kitty keyboard queries are only answered when the backend
    /// enables kitty support, which it does not.
    Xterm,
    /// custom backend: DA1, DSR 5/6
    Custom,
}

/// First parameter of a CSI sequence, 0 if absent
fn first_param(params: &Params) -> u16 {
    params.iter().next().and_then(|p| p.first()).copied().unwrap_or(0)
}

/// Is this CSI sequence a query that the backend answers?
fn is_query_csi(set: QuerySet, params: &Params, intermediates: &[u8], action: char) -> bool {
    match set {
        QuerySet::Xterm => match (action, intermediates) {
            // DA1 (CSI c, CSI 0 c) and DA2 (CSI > c)
            ('c', []) | ('c', [b'>']) => first_param(params) == 0,
            // DSR: device status (CSI 5 n, CSI 6 n)
            ('n', []) => matches!(first_param(params), 5 | 6),
            // DECRQM: report mode (CSI Pd $ p, CSI ? Pd $ p)
            ('p', [b'$']) | ('p', [b'?', b'$']) => true,
            // Text area size in chars (CSI 18 t)
            ('t', []) => first_param(params) == 18,
            _ => false,
        },
        QuerySet::Custom => match (action, intermediates) {
            // DSR (CSI 5 n, CSI 6 n)
            ('n', []) => matches!(first_param(params), 5 | 6),
            // DA1 (CSI c, CSI 0 c)
            ('c', []) => first_param(params) == 0,
            _ => false,
        },
    }
}

/// Is this OSC sequence a color query the backend answers?
/// Only the xterm (alacritty) backend answers these.
fn is_query_osc(set: QuerySet, params: &[&[u8]]) -> bool {
    if set != QuerySet::Xterm {
        return false;
    }
    match params.first().copied() {
        // OSC 10;? / 11;? / 12;? - dynamic color queries
        // OSC 4;index;? - indexed color query
        Some(b"10") | Some(b"11") | Some(b"12") | Some(b"4") => {
            params[1..].iter().any(|p| *p == b"?")
        }
        _ => false,
    }
}

/// Parser state machine kinds for tracking sequence boundaries
#[derive(Clone, Copy, PartialEq)]
enum SeqKind {
    /// Not inside a sequence
    Ground,
    /// Saw ESC, collecting a two/few-byte escape sequence
    Esc,
    /// Inside CSI (ESC [ ... final)
    Csi,
    /// Inside OSC (ESC ] ... BEL or ST)
    Osc,
    /// Inside OSC, saw ESC (expecting \ for ST)
    OscEsc,
    /// Inside a string sequence (DCS/SOS/PM/APC: ESC P/X/^/_ ... ST)
    Str,
    /// Inside a string sequence, saw ESC
    StrEsc,
}

/// vte Perform implementation plus sequence tracking.
///
/// vte itself does not report where a sequence started, and its
/// callbacks do not cover every byte (OSC bodies produce none), so
/// sequence boundaries are tracked with a small state machine fed
/// alongside vte, mirroring vte's own transitions (notably: an ESC
/// inside OSC/DCS aborts the sequence and starts a new one, and
/// OSC dispatch fires at the ESC of a ST terminator, before the \\).
/// `start` is the offset of the ESC that began the sequence in
/// progress, within the work buffer.
struct Tracker {
    set: QuerySet,
    seq: SeqKind,
    start: usize,
    /// offset of the ESC that may terminate (or abort) an OSC/string
    esc_offset: usize,
    /// a query sequence that just dispatched; the span is finalized
    /// once the sequence is fully within the released part of the
    /// buffer (an ST terminator may still be in the next chunk)
    pending: Option<(usize, usize)>,
    /// inclusive (start, end) spans of queries in the work buffer
    spans: Vec<(usize, usize)>,
    /// offset of the byte being processed
    offset: usize,
}

impl Tracker {
    fn new(set: QuerySet) -> Self {
        Tracker {
            set,
            seq: SeqKind::Ground,
            start: 0,
            esc_offset: 0,
            pending: None,
            spans: Vec::new(),
            offset: 0,
        }
    }

    /// Track sequence boundaries for one byte, before vte sees it
    fn track(&mut self, byte: u8) {
        // A completed sequence just before this byte finalizes the
        // span of a query that dispatched earlier
        if self.seq == SeqKind::Ground {
            if let Some(span) = self.pending.take() {
                self.spans.push(span);
            }
        }
        match self.seq {
            SeqKind::Ground => {
                if byte == 0x1b {
                    self.start = self.offset;
                    self.seq = SeqKind::Esc;
                }
            }
            SeqKind::Esc => match byte {
                b'[' => self.seq = SeqKind::Csi,
                b']' => self.seq = SeqKind::Osc,
                b'P' | b'X' | b'^' | b'_' => self.seq = SeqKind::Str,
                0x20..=0x2f => {} // intermediate byte, stay in Esc
                0x1b => self.start = self.offset,
                _ => self.seq = SeqKind::Ground,
            },
            SeqKind::Csi => match byte {
                0x30..=0x3f | 0x20..=0x2f => {} // params, intermediates
                0x1b => {
                    self.start = self.offset;
                    self.seq = SeqKind::Esc;
                }
                _ => self.seq = SeqKind::Ground, // final byte
            },
            SeqKind::Osc => match byte {
                0x07 => self.seq = SeqKind::Ground, // BEL terminator
                0x1b => {
                    // Terminator candidate; also where the next
                    // sequence starts if this ESC aborts the OSC
                    self.esc_offset = self.offset;
                    self.seq = SeqKind::OscEsc;
                }
                _ => {}
            },
            SeqKind::OscEsc => match byte {
                b'\\' => self.seq = SeqKind::Ground, // ST terminator
                0x1b => {}                           // stay, malformed
                // ESC aborted the OSC: a new sequence starts here
                _ => {
                    self.start = self.esc_offset;
                    self.seq = SeqKind::Esc;
                }
            },
            SeqKind::Str => match byte {
                0x1b => {
                    self.esc_offset = self.offset;
                    self.seq = SeqKind::StrEsc;
                }
                _ => {}
            },
            SeqKind::StrEsc => match byte {
                b'\\' => self.seq = SeqKind::Ground,
                0x1b => {}
                // ESC aborted the string: a new sequence starts here
                _ => {
                    self.start = self.esc_offset;
                    self.seq = SeqKind::Esc;
                }
            },
        }
    }

    fn in_seq(&self) -> bool {
        self.seq != SeqKind::Ground
    }
}

impl Perform for Tracker {
    fn print(&mut self, _: char) {}
    fn execute(&mut self, _: u8) {}
    fn put(&mut self, _: u8) {}

    fn osc_dispatch(&mut self, params: &[&[u8]], bell_terminated: bool) {
        if is_query_osc(self.set, params) {
            // vte dispatches at the ESC of the ST terminator; the span
            // must cover the trailing backslash as well. For a BEL
            // terminator it dispatches at the BEL itself.
            let end = if bell_terminated {
                self.offset
            } else {
                self.offset + 1
            };
            self.pending = Some((self.start, end));
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], _ignore: bool, action: char) {
        if is_query_csi(self.set, params, intermediates, action) {
            self.pending = Some((self.start, self.offset));
        }
    }

    fn esc_dispatch(&mut self, _: &[u8], _: bool, _: u8) {}
    fn hook(&mut self, _: &Params, _: &[u8], _: bool, _: char) {}
    fn unhook(&mut self) {}
}

/// Cap on held-back bytes for a sequence that never terminates,
/// so a broken stream cannot grow the buffer without bound
const MAX_HELD: usize = 1 << 20;

/// Scans PTY output and removes the capability queries the backend
/// answers. State persists across chunks: a sequence split over chunk
/// boundaries is held back and returned once complete, so its span is
/// always within a single returned buffer.
pub struct QueryScanner {
    parser: vte::Parser,
    tracker: Tracker,
    /// work buffer: held tail from the previous chunk plus new bytes
    buf: Vec<u8>,
}

impl QueryScanner {
    pub fn new(set: QuerySet) -> Self {
        QueryScanner {
            parser: vte::Parser::new(),
            tracker: Tracker::new(set),
            buf: Vec::new(),
        }
    }

    /// Feed a chunk of PTY output, returning the bytes to forward
    /// (the input minus answered queries)
    pub fn scan(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.buf.extend_from_slice(chunk);
        self.tracker.spans.clear();

        let from = self.buf.len() - chunk.len();
        for i in from..self.buf.len() {
            self.tracker.offset = i;
            self.tracker.track(self.buf[i]);
            let byte = self.buf[i];
            self.parser.advance(&mut self.tracker, byte);
        }

        // A trailing in-progress sequence stays held until it completes
        let mut release = if self.tracker.in_seq() {
            self.tracker.start
        } else {
            self.buf.len()
        };
        // Safety valve for unterminated sequences
        if self.buf.len() - release > MAX_HELD {
            release = self.buf.len();
            self.tracker.seq = SeqKind::Ground;
            self.tracker.pending = None;
        }

        // Finalize a query whose sequence completed within this chunk
        if let Some(span) = self.tracker.pending {
            if span.1 < release {
                self.tracker.spans.push(span);
                self.tracker.pending = None;
            }
        }

        let spans = std::mem::take(&mut self.tracker.spans);
        let out = remove_spans(&self.buf[..release], &spans).into_owned();
        self.tracker.spans = spans;

        let mut buf = std::mem::take(&mut self.buf);
        buf.drain(..release);
        self.buf = buf;

        // Offsets of held state shift along with the buffer
        if self.tracker.in_seq() {
            self.tracker.start -= release;
        }
        if let Some((start, end)) = self.tracker.pending {
            self.tracker.pending = Some((start - release, end - release));
        }

        out
    }
}

/// Copy `bytes` with the given (inclusive) spans removed
pub fn remove_spans<'a>(bytes: &'a [u8], spans: &[(usize, usize)]) -> std::borrow::Cow<'a, [u8]> {
    if spans.is_empty() {
        return std::borrow::Cow::Borrowed(bytes);
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut pos = 0;
    for &(start, end) in spans {
        out.extend_from_slice(&bytes[pos..start]);
        pos = end + 1;
    }
    out.extend_from_slice(&bytes[pos..]);
    std::borrow::Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filtered(set: QuerySet, chunks: &[&[u8]]) -> Vec<u8> {
        let mut scanner = QueryScanner::new(set);
        let mut out = Vec::new();
        for chunk in chunks {
            out.extend_from_slice(&scanner.scan(chunk));
        }
        out
    }

    #[test]
    fn xterm_filters_da_and_dsr() {
        // DA1, DA2, DSR filtered; SGR and text pass through
        let input = b"\x1b[31mred\x1b[c\x1b[>c\x1b[6n\x1b[0m";
        let out = filtered(QuerySet::Xterm, &[input]);
        assert_eq!(out, b"\x1b[31mred\x1b[0m");
    }

    #[test]
    fn xterm_filters_decrqm_and_size() {
        let input = b"A\x1b[?1$p\x1b[4$p\x1b[18tB";
        let out = filtered(QuerySet::Xterm, &[input]);
        assert_eq!(out, b"AB");
    }

    #[test]
    fn xterm_filters_osc_color_queries() {
        // Query forms filtered, set forms pass
        let input = b"\x1b]10;?\x1b\\\x1b]11;?\x07\x1b]10;#ff0000\x1b\\\x1b]4;1;?\x07";
        let out = filtered(QuerySet::Xterm, &[input]);
        assert_eq!(out, b"\x1b]10;#ff0000\x1b\\");
    }

    #[test]
    fn xterm_keeps_unanswered_queries() {
        // kitty keyboard query, modify-other-keys report, 14t:
        // the backend does not answer these, so they pass through
        let input = b"\x1b[?u\x1b[?4m\x1b[14t";
        let out = filtered(QuerySet::Xterm, &[input]);
        assert_eq!(out, input);
    }

    #[test]
    fn xterm_keeps_dcs() {
        // A properly terminated DCS passes through whole
        let input = b"\x1bPqabc\x1b\\def";
        let out = filtered(QuerySet::Xterm, &[input]);
        assert_eq!(out, input);
    }

    #[test]
    fn esc_aborts_dcs_and_starts_csi() {
        // ESC inside a DCS aborts it and starts a new sequence,
        // matching vte: the [6n after it is a real query
        let input = b"\x1bPqabc\x1b[6ndef";
        let out = filtered(QuerySet::Xterm, &[input]);
        assert_eq!(out, b"\x1bPqabcdef");
    }

    #[test]
    fn custom_filters_da_and_dsr_only() {
        let input = b"\x1b[c\x1b[6n\x1b[?1$p\x1b[18t\x1b]10;?\x1b\\";
        let out = filtered(QuerySet::Custom, &[input]);
        assert_eq!(out, b"\x1b[?1$p\x1b[18t\x1b]10;?\x1b\\");
    }

    #[test]
    fn handles_chunk_boundaries() {
        // DSR split across four chunks, with text following
        let out = filtered(QuerySet::Xterm, &[b"a\x1b", b"[", b"6", b"n", b"x"]);
        assert_eq!(out, b"ax");
    }

    #[test]
    fn osc_across_chunks() {
        let out = filtered(
            QuerySet::Xterm,
            &[b"\x1b]1", b"0;?", b"\x1b", b"\\z"],
        );
        assert_eq!(out, b"z");
    }

    #[test]
    fn multiple_queries_one_chunk() {
        let input = b"\x1b[6n\x1b[6nsuffix";
        let out = filtered(QuerySet::Xterm, &[input]);
        assert_eq!(out, b"suffix");
    }
}
