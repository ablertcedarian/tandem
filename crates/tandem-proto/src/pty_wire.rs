//! Message layout on a PTY mux channel (SPEC §8). `pty.open` / `pty.attach` answer with a
//! `PtyInfo` whose `channel_id` is the label of a daemon-opened channel at `Priority::Pty`; each
//! mux message on it starts with one tag byte. Credits on that channel are the byte window: a
//! client returns them once its terminal has processed the bytes, so a slow renderer backs up
//! into the daemon, which then skips ahead with a fresh screen snapshot instead of queueing.
//!
//! Daemon → client:
//! - [`OUTPUT`] raw terminal output.
//! - [`SNAPSHOT`] `u16 cols | u16 rows` (big endian) and a VT sequence that reproduces the
//!   screen (scrollback, cells, cursor, modes, title) on a terminal the client has just reset.
//!   Sent first on attach and again after the daemon skipped output for a slow viewer.
//! - [`RESIZE`] `u16 cols | u16 rows`: another viewer resized the PTY.
//! - [`EXIT`] JSON [`PtyExitStatus`](crate::PtyExitStatus); the daemon closes the channel next.
//!
//! Client → daemon: [`OUTPUT`] followed by input bytes (keystrokes, pastes). Small input may also
//! use the `pty.input` RPC; the channel avoids an `op_id` per keystroke.

use crate::PtyExitStatus;

pub const OUTPUT: u8 = 0;
pub const SNAPSHOT: u8 = 1;
pub const RESIZE: u8 = 2;
pub const EXIT: u8 = 3;

/// One decoded PTY channel message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PtyMessage<'a> {
    Output(&'a [u8]),
    Snapshot { cols: u16, rows: u16, vt: &'a [u8] },
    Resize { cols: u16, rows: u16 },
    Exit(PtyExitStatus),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PtyWireError {
    #[error("empty PTY message")]
    Empty,
    #[error("unknown PTY message tag {0}")]
    UnknownTag(u8),
    #[error("truncated PTY message")]
    Truncated,
    #[error("bad exit status: {0}")]
    BadExit(String),
}

pub fn output(data: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(data.len() + 1);
    v.push(OUTPUT);
    v.extend_from_slice(data);
    v
}

pub fn snapshot(cols: u16, rows: u16, vt: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(vt.len() + 5);
    v.push(SNAPSHOT);
    v.extend_from_slice(&cols.to_be_bytes());
    v.extend_from_slice(&rows.to_be_bytes());
    v.extend_from_slice(vt);
    v
}

pub fn resize(cols: u16, rows: u16) -> Vec<u8> {
    let mut v = vec![RESIZE];
    v.extend_from_slice(&cols.to_be_bytes());
    v.extend_from_slice(&rows.to_be_bytes());
    v
}

pub fn exit(status: PtyExitStatus) -> Vec<u8> {
    let mut v = vec![EXIT];
    v.extend(serde_json::to_vec(&status).expect("exit status serializes"));
    v
}

fn size(b: &[u8]) -> Result<(u16, u16), PtyWireError> {
    if b.len() < 4 {
        return Err(PtyWireError::Truncated);
    }
    Ok((
        u16::from_be_bytes([b[0], b[1]]),
        u16::from_be_bytes([b[2], b[3]]),
    ))
}

pub fn decode(payload: &[u8]) -> Result<PtyMessage<'_>, PtyWireError> {
    let (&tag, body) = payload.split_first().ok_or(PtyWireError::Empty)?;
    Ok(match tag {
        OUTPUT => PtyMessage::Output(body),
        SNAPSHOT => {
            let (cols, rows) = size(body)?;
            PtyMessage::Snapshot {
                cols,
                rows,
                vt: &body[4..],
            }
        }
        RESIZE => {
            let (cols, rows) = size(body)?;
            PtyMessage::Resize { cols, rows }
        }
        EXIT => PtyMessage::Exit(
            serde_json::from_slice(body).map_err(|e| PtyWireError::BadExit(e.to_string()))?,
        ),
        t => return Err(PtyWireError::UnknownTag(t)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        assert_eq!(decode(&output(b"hi")).unwrap(), PtyMessage::Output(b"hi"));
        assert_eq!(
            decode(&snapshot(120, 40, b"\x1b[H")).unwrap(),
            PtyMessage::Snapshot {
                cols: 120,
                rows: 40,
                vt: b"\x1b[H"
            }
        );
        assert_eq!(
            decode(&resize(1, 65535)).unwrap(),
            PtyMessage::Resize {
                cols: 1,
                rows: 65535
            }
        );
        let st = PtyExitStatus {
            code: Some(3),
            signal: None,
        };
        assert_eq!(decode(&exit(st)).unwrap(), PtyMessage::Exit(st));
        assert_eq!(decode(&[]), Err(PtyWireError::Empty));
        assert_eq!(decode(&[9]), Err(PtyWireError::UnknownTag(9)));
        assert_eq!(decode(&[SNAPSHOT, 0]), Err(PtyWireError::Truncated));
    }
}
