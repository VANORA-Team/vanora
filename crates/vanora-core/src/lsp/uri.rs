//! `file:` URI conversion for LSP messages.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

pub(crate) fn path_to_uri(path: &Path) -> Result<String> {
    let path = path
        .to_str()
        .with_context(|| format!("path {} is not valid UTF-8", path.display()))?;
    let path = normalize_path(path);
    let mut uri = String::with_capacity(path.len() + 8);
    uri.push_str("file://");
    if !path.starts_with('/') {
        uri.push('/');
    }
    for byte in path.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'.' | b'_' | b'~' | b'/' | b':')
        {
            uri.push(*byte as char);
        } else {
            uri.push('%');
            uri.push(hex_digit(byte >> 4));
            uri.push(hex_digit(byte & 0x0f));
        }
    }
    Ok(uri)
}

pub(crate) fn uri_to_path(uri: &str) -> Result<PathBuf> {
    let rest = uri
        .strip_prefix("file://")
        .with_context(|| format!("not a file URI: {uri}"))?;
    if !rest.starts_with('/') {
        bail!("file URI has an authority or relative path: {uri}");
    }
    let decoded = percent_decode(rest)?;
    if decoded.contains('\0') {
        bail!("file URI contains a NUL byte: {uri}");
    }
    #[cfg(windows)]
    let decoded = {
        let bytes = decoded.as_bytes();
        if bytes.len() >= 3
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
        {
            decoded[1..].to_owned()
        } else {
            decoded
        }
    };
    Ok(PathBuf::from(decoded))
}

fn normalize_path(path: &str) -> String {
    #[cfg(windows)]
    {
        normalize_windows_verbatim_path(path)
    }
    #[cfg(not(windows))]
    {
        path.to_owned()
    }
}

#[cfg(any(windows, test))]
fn normalize_windows_verbatim_path(path: &str) -> String {
    if let Some(rest) = path
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| path.strip_prefix(r"\\?\unc\"))
    {
        return format!("//{}", rest.replace('\\', "/"));
    }
    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    path.replace('\\', "/")
}

fn percent_decode(input: &str) -> Result<String> {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                bail!("truncated percent escape in file URI");
            }
            let high = hex_value(bytes[index + 1]).context("invalid percent escape in file URI")?;
            let low = hex_value(bytes[index + 2]).context("invalid percent escape in file URI")?;
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).context("file URI is not valid UTF-8")
}

fn hex_digit(value: u8) -> char {
    match value {
        0..=9 => (b'0' + value) as char,
        10..=15 => (b'A' + value - 10) as char,
        _ => unreachable!(),
    }
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_spaces_and_unicode() {
        let path = Path::new("/work/my project/源码/文件#1.rs");
        let uri = path_to_uri(path).unwrap();
        assert_eq!(
            uri,
            "file:///work/my%20project/%E6%BA%90%E7%A0%81/%E6%96%87%E4%BB%B6%231.rs"
        );
        assert_eq!(uri_to_path(&uri).unwrap(), path);
    }

    #[test]
    fn keeps_slashes_and_colons() {
        assert_eq!(path_to_uri(Path::new("/a/b.rs")).unwrap(), "file:///a/b.rs");
    }

    #[test]
    fn rejects_non_file_uris_and_authorities() {
        assert!(uri_to_path("https://example.com/a.rs").is_err());
        assert!(uri_to_path("file://server/a.rs").is_err());
    }

    #[test]
    fn rejects_bad_percent_escapes() {
        assert!(uri_to_path("file:///a%zz").is_err());
        assert!(uri_to_path("file:///a%2").is_err());
    }

    #[test]
    fn decodes_utf8_sequences() {
        assert_eq!(
            uri_to_path("file:///a/%E4%B8%AD.rs").unwrap(),
            PathBuf::from("/a/中.rs")
        );
    }

    #[test]
    fn normalizes_windows_verbatim_and_unc_paths() {
        assert_eq!(
            normalize_windows_verbatim_path(r"\\?\C:\work\a.rs"),
            "C:/work/a.rs"
        );
        assert_eq!(
            normalize_windows_verbatim_path(r"\\?\UNC\server\share\a.rs"),
            "//server/share/a.rs"
        );
        assert_eq!(
            normalize_windows_verbatim_path(r"\\?\unc\server\share\a.rs"),
            "//server/share/a.rs"
        );
    }
}
