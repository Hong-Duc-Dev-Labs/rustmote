//! Control records use u16 big-endian length + bounded postcard payload.
//! After FileStart there is only raw file data, delimited by the QUIC FIN.

use std::io;
use std::time::Duration;

use iroh::endpoint::{RecvStream, SendStream, VarInt};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::time::timeout;

pub const STREAM_TAG_FILE_TRANSFER: u8 = 1;
pub const CHUNK_BYTES: usize = 65_536;
pub const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
pub const CONFIRM_ABOVE_BYTES: u64 = 100_000_000;
const MAX_RECORD: usize = 512;
const IDLE: Duration = Duration::from_secs(30);
const ABORT: VarInt = VarInt::from_u32(0x41);

#[derive(Debug, Serialize, Deserialize)]
pub struct FileOffer {
    pub file_name: String,
    pub total_bytes: u64,
    pub blake3_hex: [u8; 32],
}

impl FileOffer {
    pub fn validate(&self) -> io::Result<()> {
        validate_file_name(&self.file_name)?;
        if self.total_bytes > MAX_FILE_BYTES {
            return Err(invalid("file exceeds 4 GiB"));
        }
        Ok(())
    }
}

pub fn validate_file_name(name: &str) -> io::Result<()> {
    if name.is_empty() || name.len() > 255 || name.ends_with([' ', '.'])
        || name.chars().any(|c| c.is_control() || matches!(c, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        || name.to_ascii_lowercase().ends_with(".rmpart")
    {
        return Err(invalid("invalid file name"));
    }
    let upper = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let device = matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        upper.strip_prefix(prefix).is_some_and(|suffix| {
            suffix.chars().count() == 1
                && suffix.starts_with(['1', '2', '3', '4', '5', '6', '7', '8', '9', '¹', '²', '³'])
        })
    });
    if device {
        return Err(invalid("reserved device name"));
    }
    Ok(())
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FileAccept {
    pub resume_offset: u64,
    pub prefix_blake3: [u8; 32],
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FileStart {
    pub offset: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FileComplete {
    pub ok: bool,
    pub error: Option<String>,
}

pub(super) fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub(super) fn interrupted() -> io::Error {
    io::Error::new(
        io::ErrorKind::Interrupted,
        "transfer cancelled or permission revoked",
    )
}

pub(super) async fn bounded<T, E: std::fmt::Display>(
    future: impl Future<Output = Result<T, E>>,
) -> io::Result<T> {
    timeout(IDLE, future)
        .await?
        .map_err(|e| io::Error::other(e.to_string()))
}

/// A dropped future must RESET_STREAM instead of implicitly finishing a short file.
pub(super) struct Streams {
    pub send: SendStream,
    pub recv: RecvStream,
    complete: bool,
}

impl Streams {
    pub fn new((send, recv): (SendStream, RecvStream)) -> Self {
        let _ = send.set_priority(-10);
        Self {
            send,
            recv,
            complete: false,
        }
    }

    pub async fn send_record(&mut self, record: &impl Serialize) -> io::Result<()> {
        let mut buffer = [0; MAX_RECORD + 2];
        let len = postcard::to_slice(record, &mut buffer[2..])
            .map_err(|_| invalid("invalid file record"))?
            .len();
        buffer[..2].copy_from_slice(&(len as u16).to_be_bytes());
        bounded(self.send.write_all(&buffer[..len + 2])).await
    }

    pub async fn read_record<T: DeserializeOwned>(&mut self, wait: Duration) -> io::Result<T> {
        let mut size = [0; 2];
        timeout(wait, self.recv.read_exact(&mut size))
            .await?
            .map_err(io::Error::other)?;
        let len = usize::from(u16::from_be_bytes(size));
        if len == 0 || len > MAX_RECORD {
            return Err(invalid("invalid file record length"));
        }
        let mut buffer = [0; MAX_RECORD];
        bounded(self.recv.read_exact(&mut buffer[..len])).await?;
        let (value, tail) = postcard::take_from_bytes(&buffer[..len])
            .map_err(|_| invalid("invalid file record"))?;
        if !tail.is_empty() {
            return Err(invalid("unexpected file record data"));
        }
        Ok(value)
    }

    pub fn finish(&mut self) -> io::Result<()> {
        self.send.finish().map_err(io::Error::other)?;
        self.complete = true;
        Ok(())
    }
}

impl Drop for Streams {
    fn drop(&mut self) {
        if !self.complete {
            let _ = self.recv.stop(ABORT);
            let _ = self.send.reset(ABORT);
        }
    }
}
