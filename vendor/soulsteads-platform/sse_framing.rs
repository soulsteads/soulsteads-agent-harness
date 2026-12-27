//! Allocation-free, bounded blank-line separator search on already buffered
//! bytes. Not an SSE decoder, stream manager, request or authorization layer.

use std::num::NonZeroUsize;

/// Choose the existing consumer's delimiter interpretation explicitly.
/// These policies intentionally differ for CR-only and mixed line endings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlankLinePolicy {
    /// Literal LF LF or CRLF CRLF only, as used in ACP and Messaging's
    /// native OpenCode frame scanners.
    LiteralLfOrCrLfPairs,
    /// Two consecutive LF, CR, or CRLF tokens, including mixed pairs.
    /// A CR at the current input end completes immediately (Harness policy).
    AdjacentLineEndTokens,
}

/// Offsets are relative to the supplied slice. End includes the separator.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlankLineScan {
    Complete {
        separator_start: usize,
        frame_end: usize,
    },
    /// No complete separator within the supplied bytes and approved bound.
    Incomplete,
    /// No complete separator within the bound and additional bytes exist.
    LimitExceeded,
}

/// Find the earliest complete blank-line separator, inclusive of the
/// consumer's approved positive byte limit. Only the bounded prefix is
/// scanned, with at most one lookahead byte to resolve a CRLF token at the
/// boundary. A complete first frame still succeeds if the slice contains
/// additional frames beyond the limit.
///
/// Callers own all upstream capture/response/event limits, buffer growth,
/// suffix retention and scan-cursor bookkeeping. To retain ACP's previously
/// checked-prefix optimization, scan only its verified retained overlap
/// suffix with the remaining frame bound and translate the offsets. The
/// adjacent token policy expects a slice starting at the frame beginning.
/// No bytes are normalized or discarded here; BOM, split-CRLF skip state,
/// whitespace, UTF-8, event fields, EOF, terminal callbacks, routing and
/// provider/session authority are exclusively consumer responsibilities.
pub fn scan_first_blank_line(
    input: &[u8],
    policy: BlankLinePolicy,
    frame_limit: NonZeroUsize,
) -> BlankLineScan {
    let limit = frame_limit.get();
    let within = input.len().min(limit);
    match policy {
        BlankLinePolicy::LiteralLfOrCrLfPairs => {
            let bounded = &input[..within];
            for i in 0..bounded.len() {
                let rest = &bounded[i..];
                let width = if rest.starts_with(b"\n\n") {
                    2
                } else if rest.starts_with(b"\r\n\r\n") {
                    4
                } else {
                    continue;
                };
                return BlankLineScan::Complete {
                    separator_start: i,
                    frame_end: i + width,
                };
            }
        }
        BlankLinePolicy::AdjacentLineEndTokens => {
            let mut i = 0;
            let mut previous_end = None;
            while i < within {
                let width = match input[i] {
                    b'\n' => 1,
                    b'\r' if input.get(i + 1) == Some(&b'\n') => 2,
                    b'\r' => 1,
                    _ => {
                        previous_end = None;
                        i += 1;
                        continue;
                    }
                };
                // Never count only the CR of a known CRLF pair at the
                // byte limit. Its second byte is part of that token.
                if width > within - i {
                    break;
                }
                if let Some(separator_start) = previous_end {
                    return BlankLineScan::Complete {
                        separator_start,
                        frame_end: i + width,
                    };
                }
                previous_end = Some(i);
                i += width;
            }
        }
    }
    if input.len() > limit {
        BlankLineScan::LimitExceeded
    } else {
        BlankLineScan::Incomplete
    }
}
