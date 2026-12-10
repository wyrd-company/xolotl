//! HTTP content decoding for the capture copy.

use async_compression::tokio::bufread::{BrotliDecoder, GzipDecoder, ZlibDecoder, ZstdDecoder};
use tokio::io::{AsyncBufRead, AsyncRead};

type Reader = Box<dyn AsyncRead + Send + Unpin>;

#[derive(Debug)]
pub(super) enum Coding {
    Gzip,
    Deflate,
    Brotli,
    Zstd,
}

impl Coding {
    pub(super) fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "gzip" | "x-gzip" => Some(Self::Gzip),
            "deflate" => Some(Self::Deflate),
            "br" => Some(Self::Brotli),
            "zstd" => Some(Self::Zstd),
            _ => None,
        }
    }

    pub(super) fn reader(self, input: impl AsyncBufRead + Send + Unpin + 'static) -> Reader {
        match self {
            Self::Gzip => {
                let mut reader = GzipDecoder::new(input);
                reader.multiple_members(true);
                Box::new(reader)
            }
            Self::Deflate => {
                let mut reader = ZlibDecoder::new(input);
                reader.multiple_members(true);
                Box::new(reader)
            }
            Self::Brotli => {
                let mut reader = BrotliDecoder::new(input);
                reader.multiple_members(true);
                Box::new(reader)
            }
            Self::Zstd => {
                let mut reader = ZstdDecoder::new_for_http(input);
                reader.multiple_members(true);
                Box::new(reader)
            }
        }
    }
}

/// Decode a whole body in the coding of its `Content-Encoding` header.
/// `None` when the header names no single supported coding, or the body
/// doesn't decode to its end.
pub(crate) async fn decode(header: &str, data: &[u8]) -> Option<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let mut codings = header.split(',').map(str::trim).filter(|c| !c.is_empty() && !c.eq_ignore_ascii_case("identity"));
    let coding = match (codings.next(), codings.next()) {
        (None, _) => return Some(data.to_vec()),
        (Some(name), None) => Coding::parse(name)?,
        _ => return None,
    };
    let mut out = Vec::new();
    coding.reader(std::io::Cursor::new(data.to_vec())).read_to_end(&mut out).await.ok()?;
    Some(out)
}
