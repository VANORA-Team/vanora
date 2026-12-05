//! JSONL input framing, decoding, and output for the stdio frontend.

use std::{
    io::{self, BufRead, Write},
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result};
use serde::Serialize;
use tokio::sync::mpsc;
use vanora_core::{BashExecutionResult, SideAnswer};
use vanora_protocol::{
    BrowserControlRequest, ComputerUseControlRequest, RpcInputRecord, RpcOutputRecord, RpcResponse,
    RpcStdioInput, SideQuestionControlRequest,
    commands::{is_known_stdio_record_type, unknown_record_correlation},
    parse_stdio_input, serialize_jsonl_record,
};

use super::lock;

// A 16 MiB source-image budget can expand to about 21.34 MiB of base64; leave
// the remaining space for JSON fields and line framing.
const MAX_RPC_RECORD_BYTES: usize = 24 * 1024 * 1024;

pub(super) type Output = Arc<Mutex<io::Stdout>>;

pub(super) enum InputRecord {
    Record(RpcInputRecord),
    ComputerUse(ComputerUseControlRequest),
    Browser(BrowserControlRequest),
    SideQuestion(SideQuestionControlRequest),
    SideQuestionFinished {
        question_id: String,
        generation: u64,
        cancelled_flag: bool,
        result: std::result::Result<Option<SideAnswer>, String>,
    },
    /// A syntactically valid command object whose `type` is not supported.
    UnknownCommand {
        id: Option<String>,
        command: String,
    },
    BashFinished {
        id: Option<String>,
        result: std::result::Result<BashExecutionResult, String>,
    },
    ParseError(String),
    ReadError(String),
    Eof,
}

enum LimitedLine {
    Eof,
    Complete,
    TooLarge,
}

pub(super) fn write_record<T: Serialize>(output: &Output, record: &T) -> Result<()> {
    let line = serialize_jsonl_record(record).context("serialize JSONL output record")?;
    let mut stdout = lock(output);
    stdout
        .write_all(&line)
        .context("write JSONL output record")?;
    stdout.flush().context("flush JSONL output record")?;
    Ok(())
}

pub(super) fn write_response(output: &Output, response: RpcResponse) -> Result<()> {
    write_record(output, &RpcOutputRecord::Response(response))
}

pub(super) fn write_failure(
    output: &Output,
    id: Option<String>,
    command: impl Into<String>,
    error: impl Into<String>,
) -> Result<()> {
    write_response(output, RpcResponse::failure(id, command, error))
}

pub(super) fn spawn_input_reader(sender: mpsc::UnboundedSender<InputRecord>) {
    std::thread::spawn(move || {
        let stdin = io::stdin();
        let mut input = stdin.lock();
        let mut line = Vec::new();
        loop {
            match read_limited_line(&mut input, &mut line) {
                Ok(LimitedLine::Eof) => {
                    let _ = sender.send(InputRecord::Eof);
                    return;
                }
                Ok(LimitedLine::TooLarge) => {
                    let error =
                        format!("JSONL record exceeds the {MAX_RPC_RECORD_BYTES}-byte limit");
                    if sender.send(InputRecord::ParseError(error)).is_err() {
                        return;
                    }
                }
                Ok(LimitedLine::Complete) => match parse_stdio_input(&line) {
                    Ok(RpcStdioInput::Record(record)) => {
                        if sender.send(InputRecord::Record(record)).is_err() {
                            return;
                        }
                    }
                    Ok(RpcStdioInput::ComputerUse(request)) => {
                        if sender.send(InputRecord::ComputerUse(request)).is_err() {
                            return;
                        }
                    }
                    Ok(RpcStdioInput::Browser(request)) => {
                        if sender.send(InputRecord::Browser(request)).is_err() {
                            return;
                        }
                    }
                    Ok(RpcStdioInput::SideQuestion(request)) => {
                        if sender.send(InputRecord::SideQuestion(request)).is_err() {
                            return;
                        }
                    }
                    Err(error) => {
                        if let Some((id, command)) = unknown_command_record(&line) {
                            if sender
                                .send(InputRecord::UnknownCommand { id, command })
                                .is_err()
                            {
                                return;
                            }
                            continue;
                        }
                        if sender
                            .send(InputRecord::ParseError(error.to_string()))
                            .is_err()
                        {
                            return;
                        }
                    }
                },
                Err(error) => {
                    let _ = sender.send(InputRecord::ReadError(error.to_string()));
                    return;
                }
            }
        }
    });
}

/// Recover the correlation ID and command name from an unknown command object.
/// This lets every well-formed request receive a correlated failure response;
/// a known command that fails to decode keeps the generic parse error.
fn unknown_command_record(line: &[u8]) -> Option<(Option<String>, String)> {
    let value: serde_json::Value = serde_json::from_slice(line).ok()?;
    unknown_record_correlation(&value, is_known_stdio_record_type)
}

fn read_limited_line(input: &mut impl BufRead, line: &mut Vec<u8>) -> io::Result<LimitedLine> {
    line.clear();
    let mut too_large = false;
    loop {
        let (bytes_to_consume, has_newline) = {
            let available = input.fill_buf()?;
            if available.is_empty() {
                return Ok(if too_large {
                    LimitedLine::TooLarge
                } else if line.is_empty() {
                    LimitedLine::Eof
                } else {
                    LimitedLine::Complete
                });
            }

            let newline = available.iter().position(|byte| *byte == b'\n');
            let bytes_to_consume = newline.map_or(available.len(), |index| index + 1);
            if !too_large {
                let remaining = MAX_RPC_RECORD_BYTES.saturating_sub(line.len());
                if bytes_to_consume <= remaining {
                    line.extend_from_slice(&available[..bytes_to_consume]);
                } else {
                    too_large = true;
                    line.clear();
                }
            }
            (bytes_to_consume, newline.is_some())
        };

        input.consume(bytes_to_consume);
        if has_newline {
            return Ok(if too_large {
                LimitedLine::TooLarge
            } else {
                LimitedLine::Complete
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vanora_protocol::parse_input_record;

    #[test]
    fn unknown_commands_keep_their_request_id_and_name() {
        let line = br#"{"type": "set_theme", "id": "req-1"}"#;
        assert!(parse_input_record(line).is_err());
        assert_eq!(
            unknown_command_record(line),
            Some((Some("req-1".to_owned()), "set_theme".to_owned()))
        );
        assert!(!is_known_stdio_record_type("set_theme"));
        assert!(is_known_stdio_record_type("switch_session"));
        assert!(is_known_stdio_record_type("get_state"));
        assert!(is_known_stdio_record_type("computer_use_stop"));
        assert_eq!(
            unknown_command_record(br#"{"type": "switch_session", "id": "req-2"}"#),
            None,
            "a known command that fails to decode keeps the parse error"
        );
        assert_eq!(
            unknown_command_record(br#"{"type":"computer_use_stop","id":7}"#),
            None
        );
        assert_eq!(unknown_command_record(b"not json"), None);
    }
}
