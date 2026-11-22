//! One-record-per-line framing for the adapter protocol.

use anyhow::{Context, Result, bail};
use serde::{Serialize, de::DeserializeOwned};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

/// Largest accepted size of one JSON line.
pub const MAX_RECORD_BYTES: usize = 24 * 1024 * 1024;

/// Reads newline-delimited records and keeps a partly read record between
/// calls.
///
/// [`RecordReader::next_record`] is cancel safe: when its future is dropped,
/// for example because another `tokio::select!` branch won, the bytes it
/// already consumed stay in the reader and the next call continues the same
/// record. Use this type whenever a read can race other work.
#[derive(Debug)]
pub struct RecordReader<R> {
    reader: R,
    partial: Vec<u8>,
    max_bytes: usize,
}

impl<R> RecordReader<R>
where
    R: AsyncBufRead + Unpin,
{
    /// Wrap a buffered reader. Records longer than `max_bytes` are rejected.
    pub fn new(reader: R, max_bytes: usize) -> Self {
        Self {
            reader,
            partial: Vec::new(),
            max_bytes,
        }
    }

    /// Read one newline-delimited record.
    ///
    /// The returned bytes exclude the trailing LF and a preceding CR.
    /// `Ok(None)` means the stream ended before any byte of the next record. A
    /// partial record at EOF is returned so a closing peer can still flush its
    /// last line.
    pub async fn next_record(&mut self) -> Result<Option<Vec<u8>>> {
        let max_bytes = self.max_bytes;
        loop {
            // `fill_buf` is the only await point. Every consumed byte is moved
            // into `partial` before the next one, so cancellation loses nothing.
            let available = self
                .reader
                .fill_buf()
                .await
                .context("read channel record")?;
            if available.is_empty() {
                return if self.partial.is_empty() {
                    Ok(None)
                } else {
                    let mut record = std::mem::take(&mut self.partial);
                    trim_trailing_carriage_return(&mut record);
                    Ok(Some(record))
                };
            }
            if let Some(newline) = available.iter().position(|byte| *byte == b'\n') {
                let length = self.partial.len() + newline;
                if length > max_bytes {
                    self.partial = Vec::new();
                    bail!(
                        "channel record exceeds the {max_bytes}-byte limit (read at least {length} bytes)"
                    );
                }
                self.partial.extend_from_slice(&available[..newline]);
                self.reader.consume(newline + 1);
                let mut record = std::mem::take(&mut self.partial);
                trim_trailing_carriage_return(&mut record);
                return Ok(Some(record));
            }
            let len = available.len();
            if self.partial.len() + len > max_bytes {
                self.partial = Vec::new();
                bail!("channel record exceeds the {max_bytes}-byte limit");
            }
            self.partial.extend_from_slice(available);
            self.reader.consume(len);
        }
    }

    /// Read and decode one record. Cancel safe like [`Self::next_record`].
    pub async fn next_json<T>(&mut self) -> Result<Option<T>>
    where
        T: DeserializeOwned,
    {
        let Some(record) = self.next_record().await? else {
            return Ok(None);
        };
        let value = serde_json::from_slice(&record).context("decode channel record")?;
        Ok(Some(value))
    }

    /// The wrapped reader.
    pub fn get_mut(&mut self) -> &mut R {
        &mut self.reader
    }
}

/// Read one newline-delimited record.
///
/// The returned bytes exclude the trailing LF and a preceding CR. `Ok(None)`
/// means the stream ended before any byte of the next record. A partial record
/// at EOF is returned so a closing adapter can still flush its last line.
///
/// This function is **not** cancel safe: bytes of a partly read record are
/// lost when the future is dropped. Use [`RecordReader`] inside
/// `tokio::select!`.
pub async fn read_record<R>(reader: &mut R, max_bytes: usize) -> Result<Option<Vec<u8>>>
where
    R: AsyncBufRead + Unpin,
{
    RecordReader::new(reader, max_bytes).next_record().await
}

/// Read and decode one record. Not cancel safe; see [`read_record`].
pub async fn read_json<R, T>(reader: &mut R, max_bytes: usize) -> Result<Option<T>>
where
    R: AsyncBufRead + Unpin,
    T: DeserializeOwned,
{
    RecordReader::new(reader, max_bytes).next_json().await
}

/// Write one record followed by LF and flush it.
pub async fn write_record<W, T>(writer: &mut W, record: &T) -> Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let mut line = serde_json::to_vec(record).context("encode channel record")?;
    if line.len() > MAX_RECORD_BYTES {
        bail!(
            "encoded channel record is {} bytes; limit is {MAX_RECORD_BYTES} bytes",
            line.len()
        );
    }
    line.push(b'\n');
    writer
        .write_all(&line)
        .await
        .context("write channel record")?;
    writer.flush().await.context("flush channel record")
}

fn trim_trailing_carriage_return(record: &mut Vec<u8>) {
    if record.last() == Some(&b'\r') {
        record.pop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{BufReader, duplex};

    #[tokio::test]
    async fn reads_and_writes_one_record_per_line() {
        let (mut client, server) = duplex(1024);
        write_record(&mut client, &serde_json::json!({"type": "hello"}))
            .await
            .expect("write");
        let mut reader = BufReader::new(server);
        let record: serde_json::Value = read_json(&mut reader, MAX_RECORD_BYTES)
            .await
            .expect("read")
            .expect("record");
        assert_eq!(record["type"], "hello");
    }

    #[tokio::test]
    async fn accepts_crlf_and_a_final_record_without_a_newline() {
        let (mut client, server) = duplex(1024);
        client
            .write_all(b"{\"a\":1}\r\n{\"b\":2}")
            .await
            .expect("write");
        drop(client);
        let mut reader = BufReader::new(server);
        let first: serde_json::Value = read_json(&mut reader, MAX_RECORD_BYTES)
            .await
            .expect("first")
            .expect("first record");
        let second: serde_json::Value = read_json(&mut reader, MAX_RECORD_BYTES)
            .await
            .expect("second")
            .expect("second record");
        assert_eq!(first["a"], 1);
        assert_eq!(second["b"], 2);
        let end: Option<serde_json::Value> =
            read_json(&mut reader, MAX_RECORD_BYTES).await.expect("end");
        assert!(end.is_none());
    }

    #[tokio::test]
    async fn rejects_a_record_over_the_limit() {
        let (mut client, server) = duplex(1024);
        client
            .write_all(b"{\"a\":\"0123456789\"}\n")
            .await
            .expect("write");
        drop(client);
        let mut reader = BufReader::new(server);
        let error = read_record(&mut reader, 8)
            .await
            .expect_err("limit must fail");
        assert!(error.to_string().contains("limit"));
    }

    #[tokio::test]
    async fn reports_a_decode_failure() {
        let (mut client, server) = duplex(1024);
        client.write_all(b"not json\n").await.expect("write");
        drop(client);
        let mut reader = BufReader::new(server);
        let error = read_json::<_, serde_json::Value>(&mut reader, MAX_RECORD_BYTES)
            .await
            .expect_err("decode must fail");
        assert!(error.to_string().contains("decode channel record"));
    }

    #[tokio::test]
    async fn a_cancelled_read_keeps_the_partial_record() {
        let (mut client, server) = duplex(64 * 1024);
        let mut reader =
            RecordReader::new(BufReader::with_capacity(8 * 1024, server), MAX_RECORD_BYTES);
        let message = "x".repeat(20_000);
        let mut line =
            serde_json::to_vec(&serde_json::json!({"message": message})).expect("encode");
        line.push(b'\n');
        let (first, second) = line.split_at(10_000);
        client.write_all(first).await.expect("first half");
        // Another select! branch wins while the record is half read.
        let pending =
            tokio::time::timeout(std::time::Duration::from_millis(50), reader.next_record()).await;
        assert!(pending.is_err(), "the read should still be waiting");
        client.write_all(second).await.expect("second half");
        let record: serde_json::Value = reader
            .next_json()
            .await
            .expect("read after cancellation")
            .expect("record");
        assert_eq!(record["message"], message.as_str());
    }
}
