//! Newline-delimited JSON framing for JSON-RPC 2.0 messages.

#[cfg(test)]
use std::io::BufRead;

#[cfg(test)]
use loom_core::ErrorKind;
use loom_core::{ErrorPhase, LoomError};
use serde_json::Value;

use crate::protocol::DEFAULT_MAX_MESSAGE_BYTES;

/// Encodes one JSON object per line and reads bounded lines back.
#[derive(Debug, Clone)]
pub(crate) struct LfCodec {
    max_message_bytes: usize,
}

impl LfCodec {
    pub(crate) fn new(max_message_bytes: usize) -> Self {
        Self {
            max_message_bytes: max_message_bytes.max(1),
        }
    }

    pub(crate) fn encode(&self, value: &Value) -> Result<Vec<u8>, LoomError> {
        let bytes = serde_json::to_vec(value).map_err(|error| {
            protocol_error(format!("failed to serialize JSON-RPC message: {error}"))
        })?;
        if bytes.len() > self.max_message_bytes {
            return Err(self.oversized_error());
        }
        let mut frame = bytes;
        frame.push(b'\n');
        Ok(frame)
    }

    /// Reads the next non-empty line and parses it as JSON. Returns `Ok(None)`
    /// only on EOF with no buffered partial line.
    #[cfg(test)]
    pub(crate) fn read_frame<R: BufRead>(
        &self,
        reader: &mut R,
    ) -> Result<Option<Value>, LoomError> {
        let mut line = Vec::new();
        loop {
            let available = reader.fill_buf().map_err(|error| {
                LoomError::new(
                    ErrorKind::Upstream,
                    format!("failed to read extension process output: {error}"),
                )
                .with_phase(ErrorPhase::Transport)
            })?;
            if available.is_empty() {
                if line.is_empty() {
                    return Ok(None);
                }
                if line.iter().all(|byte: &u8| byte.is_ascii_whitespace()) {
                    return Ok(None);
                }
                return self.parse_line(&line).map(Some);
            }
            match available.iter().position(|byte| *byte == b'\n') {
                Some(position) => {
                    if line.len() + position > self.max_message_bytes {
                        return Err(self.oversized_error());
                    }
                    line.extend_from_slice(&available[..position]);
                    reader.consume(position + 1);
                    if line.iter().all(|byte: &u8| byte.is_ascii_whitespace()) {
                        line.clear();
                        continue;
                    }
                    return self.parse_line(&line).map(Some);
                }
                None => {
                    if line.len() + available.len() > self.max_message_bytes {
                        return Err(self.oversized_error());
                    }
                    line.extend_from_slice(available);
                    let consumed = available.len();
                    reader.consume(consumed);
                }
            }
        }
    }

    #[cfg(test)]
    fn parse_line(&self, line: &[u8]) -> Result<Value, LoomError> {
        serde_json::from_slice(line)
            .map_err(|error| protocol_error(format!("invalid JSON-RPC message: {error}")))
    }

    fn oversized_error(&self) -> LoomError {
        protocol_error(format!(
            "JSON-RPC message exceeds maximum size of {} bytes",
            self.max_message_bytes
        ))
    }
}

impl Default for LfCodec {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_MESSAGE_BYTES)
    }
}

fn protocol_error(message: impl Into<String>) -> LoomError {
    LoomError::new(loom_core::ErrorKind::Upstream, message).with_phase(ErrorPhase::Protocol)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Cursor;

    #[test]
    fn encode_is_single_line_and_round_trips() {
        let codec = LfCodec::new(1024);
        let value = json!({"jsonrpc": "2.0", "method": "x", "params": {"text": "a\nb"}});
        let frame = codec.encode(&value).unwrap();
        assert_eq!(frame.iter().filter(|byte| **byte == b'\n').count(), 1);
        assert_eq!(*frame.last().unwrap(), b'\n');
        let mut reader = Cursor::new(frame);
        assert_eq!(codec.read_frame(&mut reader).unwrap(), Some(value));
        assert_eq!(codec.read_frame(&mut reader).unwrap(), None);
    }

    #[test]
    fn read_frame_skips_blank_lines_and_accepts_final_line() {
        let codec = LfCodec::new(1024);
        let mut reader = Cursor::new(b"\n  \n{\"a\":1}\n\r\n{\"b\":2}".to_vec());
        assert_eq!(
            codec.read_frame(&mut reader).unwrap(),
            Some(json!({"a": 1}))
        );
        assert_eq!(
            codec.read_frame(&mut reader).unwrap(),
            Some(json!({"b": 2}))
        );
        assert_eq!(codec.read_frame(&mut reader).unwrap(), None);
    }

    #[test]
    fn malformed_json_is_a_protocol_error() {
        let codec = LfCodec::new(1024);
        let mut reader = Cursor::new(b"{not json}\n".to_vec());
        let error = codec.read_frame(&mut reader).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Upstream);
        assert_eq!(error.phase, Some(ErrorPhase::Protocol));
        assert!(error.message.contains("invalid JSON-RPC message"));
    }

    #[test]
    fn oversized_lines_are_rejected_without_unbounded_buffering() {
        let codec = LfCodec::new(8);
        let mut reader = Cursor::new(b"{\"a\":\"123456789\"}\n".to_vec());
        let error = codec.read_frame(&mut reader).unwrap_err();
        assert!(error.message.contains("exceeds maximum size"));
        assert!(codec.encode(&json!({"too": "long"})).is_err());
        assert!(codec.encode(&json!({"ok": 1})).is_ok());
    }
}
