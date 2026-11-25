//! Bounded newline-delimited JSON for desktop-helper IPC.

use serde::{Serialize, de::DeserializeOwned};
use std::{
    fmt,
    io::{self, BufRead, Write},
};

/// Maximum bytes before the LF delimiter, including an optional CR on input.
pub const MAX_RECORD_BYTES: usize = 8 * 1024 * 1024;

/// A desktop-helper IPC record could not be read or written.
#[derive(Debug)]
pub enum FramingError {
    Io(io::Error),
    Json(serde_json::Error),
    TooLarge { limit: usize },
    Truncated,
    EmbeddedNewline,
    Poisoned,
}

impl fmt::Display for FramingError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "desktop IPC I/O error: {error}"),
            Self::Json(error) => write!(formatter, "invalid desktop IPC JSON: {error}"),
            Self::TooLarge { limit } => {
                write!(formatter, "desktop IPC record exceeds {limit} bytes")
            }
            Self::Truncated => formatter.write_str("desktop IPC record ended before its delimiter"),
            Self::EmbeddedNewline => {
                formatter.write_str("desktop IPC record contains a literal LF")
            }
            Self::Poisoned => formatter.write_str("desktop IPC framing is no longer usable"),
        }
    }
}

impl std::error::Error for FramingError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Json(error) => Some(error),
            _ => None,
        }
    }
}

/// A reader for one side of a desktop-helper IPC connection.
pub struct FramedReader<R> {
    inner: R,
    poisoned: bool,
}

impl<R: BufRead> FramedReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            poisoned: false,
        }
    }

    /// Read a complete record, or return `None` at EOF between records.
    ///
    /// A framing or decoding error is terminal. A caller must discard this
    /// connection so the remainder of a malformed record cannot become input.
    pub fn read<T: DeserializeOwned>(&mut self) -> Result<Option<T>, FramingError> {
        self.read_with_limit(MAX_RECORD_BYTES)
    }

    fn read_with_limit<T: DeserializeOwned>(
        &mut self,
        limit: usize,
    ) -> Result<Option<T>, FramingError> {
        if self.poisoned {
            return Err(FramingError::Poisoned);
        }
        let result = read_record(&mut self.inner, limit);
        self.poisoned = result.is_err();
        result
    }
}

fn read_record<T: DeserializeOwned>(
    reader: &mut impl BufRead,
    limit: usize,
) -> Result<Option<T>, FramingError> {
    let mut bytes = Vec::new();
    loop {
        let available = match reader.fill_buf() {
            Ok(available) => available,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(FramingError::Io(error)),
        };
        if available.is_empty() {
            return if bytes.is_empty() {
                Ok(None)
            } else {
                Err(FramingError::Truncated)
            };
        }

        let remaining = limit - bytes.len();
        let scan = available.len().min(remaining + 1);
        if let Some(newline) = available[..scan].iter().position(|byte| *byte == b'\n') {
            extend_record(&mut bytes, &available[..newline], limit);
            reader.consume(newline + 1);
            let json = bytes.strip_suffix(b"\r").unwrap_or(&bytes);
            return serde_json::from_slice(json)
                .map(Some)
                .map_err(FramingError::Json);
        }
        if available.len() > remaining {
            return Err(FramingError::TooLarge { limit });
        }
        let consumed = available.len();
        extend_record(&mut bytes, available, limit);
        reader.consume(consumed);
    }
}

/// A writer for one side of a desktop-helper IPC connection.
pub struct FramedWriter<W> {
    inner: W,
    poisoned: bool,
}

impl<W: Write> FramedWriter<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            poisoned: false,
        }
    }

    /// Write one compact JSON record and an LF delimiter, then flush it.
    ///
    /// The writer serializes the whole record within the limit before touching
    /// the transport. A transport error can leave a partial record, so it makes
    /// this writer unusable for further requests.
    pub fn write<T: Serialize>(&mut self, record: &T) -> Result<(), FramingError> {
        self.write_with_limit(record, MAX_RECORD_BYTES)
    }

    fn write_with_limit<T: Serialize>(
        &mut self,
        record: &T,
        limit: usize,
    ) -> Result<(), FramingError> {
        if self.poisoned {
            return Err(FramingError::Poisoned);
        }
        let mut buffer = RecordBuffer {
            bytes: Vec::new(),
            limit,
            exceeded_limit: false,
        };
        if let Err(error) = serde_json::to_writer(&mut buffer, record) {
            return if buffer.exceeded_limit {
                Err(FramingError::TooLarge { limit })
            } else {
                Err(FramingError::Json(error))
            };
        }
        // A custom Serialize implementation can include raw JSON whitespace.
        if buffer.bytes.contains(&b'\n') {
            return Err(FramingError::EmbeddedNewline);
        }

        let result = self
            .inner
            .write_all(&buffer.bytes)
            .and_then(|()| self.inner.write_all(b"\n"))
            .and_then(|()| {
                loop {
                    match self.inner.flush() {
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                        result => break result,
                    }
                }
            });
        self.poisoned = result.is_err();
        result.map_err(FramingError::Io)
    }
}

struct RecordBuffer {
    bytes: Vec<u8>,
    limit: usize,
    exceeded_limit: bool,
}

impl Write for RecordBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit - self.bytes.len() {
            self.exceeded_limit = true;
            return Err(io::Error::other(
                "desktop IPC record exceeds the wire limit",
            ));
        }
        extend_record(&mut self.bytes, bytes, self.limit);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn extend_record(record: &mut Vec<u8>, bytes: &[u8], limit: usize) {
    let length = record.len() + bytes.len();
    if length > record.capacity() {
        let capacity = record.capacity().saturating_mul(2).max(length).min(limit);
        record.reserve_exact(capacity - record.len());
    }
    record.extend_from_slice(bytes);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, Cursor};

    #[test]
    fn accepts_multiple_records_and_clean_eof_across_buffer_boundaries() {
        let input = Cursor::new(b"\"a\\nb\"\r\n123\n");
        let mut reader = FramedReader::new(BufReader::with_capacity(1, input));
        assert_eq!(reader.read::<String>().unwrap().as_deref(), Some("a\nb"));
        assert_eq!(reader.read::<u16>().unwrap(), Some(123));
        assert_eq!(reader.read::<u16>().unwrap(), None);
    }

    #[test]
    fn bounds_include_cr_but_not_the_lf() {
        let mut reader = FramedReader::new(Cursor::new(b"123\n12\r\n123\r\n"));
        assert_eq!(reader.read_with_limit::<u16>(3).unwrap(), Some(123));
        assert_eq!(reader.read_with_limit::<u16>(3).unwrap(), Some(12));
        assert!(matches!(
            reader.read_with_limit::<u16>(3),
            Err(FramingError::TooLarge { limit: 3 })
        ));
        assert!(matches!(reader.read::<u16>(), Err(FramingError::Poisoned)));
    }

    #[test]
    fn refuses_to_parse_truncated_or_invalid_records() {
        let mut reader = FramedReader::new(Cursor::new(b"123"));
        assert!(matches!(reader.read::<u16>(), Err(FramingError::Truncated)));

        let mut reader = FramedReader::new(Cursor::new(b"\n123\n"));
        assert!(matches!(reader.read::<u16>(), Err(FramingError::Json(_))));
        assert!(matches!(reader.read::<u16>(), Err(FramingError::Poisoned)));
    }

    #[test]
    fn an_oversized_partial_record_cannot_replay_its_suffix() {
        let input = Cursor::new(b"9999999\n123\n");
        let mut reader = FramedReader::new(BufReader::with_capacity(2, input));
        assert!(matches!(
            reader.read_with_limit::<u16>(3),
            Err(FramingError::TooLarge { limit: 3 })
        ));
        assert!(matches!(reader.read::<u16>(), Err(FramingError::Poisoned)));
    }

    #[test]
    fn writer_checks_size_before_emitting_bytes_and_escapes_newlines() {
        let mut bytes = Vec::new();
        let mut writer = FramedWriter::new(&mut bytes);
        assert!(matches!(
            writer.write_with_limit(&1234_u16, 3),
            Err(FramingError::TooLarge { limit: 3 })
        ));
        writer.write_with_limit(&123_u16, 3).unwrap();
        writer.write(&"a\nb").unwrap();
        assert_eq!(bytes, b"123\n\"a\\nb\"\n");
    }

    #[test]
    fn partial_transport_write_poisons_the_connection() {
        struct PartialWriter(bool);

        impl Write for PartialWriter {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                if std::mem::replace(&mut self.0, true) {
                    return Err(io::Error::from(io::ErrorKind::BrokenPipe));
                }
                Ok(1)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut writer = FramedWriter::new(PartialWriter(false));
        assert!(matches!(writer.write(&123_u16), Err(FramingError::Io(_))));
        assert!(matches!(
            writer.write(&123_u16),
            Err(FramingError::Poisoned)
        ));
    }
}
