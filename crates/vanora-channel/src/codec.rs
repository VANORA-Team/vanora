//! One-record-per-line framing for the adapter protocol.

use anyhow::{Context, Result, bail};
use serde::{Serialize, de::DeserializeOwned};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

/// Largest accepted size of one JSON line.
pub const MAX_RECORD_BYTES: usize = 24 * 1024 * 1024;

/// Read one newline-delimited record.
///
/// The returned bytes exclude the trailing LF and a preceding CR. `Ok(None)`
/// means the stream ended before any byte of the next record. A partial record
/// at EOF is returned so a closing adapter can still flush its last line.
pub async fn read_record<R>(reader: &mut R, max_bytes: usize) -> Result<Option<Vec<u8>>>
where
    R: AsyncBufRead + Unpin,
{
    let mut record = Vec::new();
    loop {
        let available = reader.fill_buf().await.context("read channel record")?;
        if available.is_empty() {
            return if record.is_empty() {
                Ok(None)
            } else {
                trim_trailing_carriage_return(&mut record);
                Ok(Some(record))
            };
        }
        if let Some(newline) = available.iter().position(|byte| *byte == b'\n') {
            if record.len() + newline > max_bytes {
                bail!(
                    "channel record exceeds the {max_bytes}-byte limit (read at least {} bytes)",
                    record.len() + newline
                );
            }
            record.extend_from_slice(&available[..newline]);
            reader.consume(newline + 1);
            trim_trailing_carriage_return(&mut record);
            return Ok(Some(record));
        }
        let len = available.len();
        if record.len() + len > max_bytes {
            bail!("channel record exceeds the {max_bytes}-byte limit");
        }
        record.extend_from_slice(available);
        reader.consume(len);
    }
}

/// Read and decode one record.
pub async fn read_json<R, T>(reader: &mut R, max_bytes: usize) -> Result<Option<T>>
where
    R: AsyncBufRead + Unpin,
    T: DeserializeOwned,
{
    let Some(record) = read_record(reader, max_bytes).await? else {
        return Ok(None);
    };
    let value = serde_json::from_slice(&record).context("decode channel record")?;
    Ok(Some(value))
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
}
