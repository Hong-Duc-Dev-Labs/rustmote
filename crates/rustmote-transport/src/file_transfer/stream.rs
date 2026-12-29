use std::io::{self, SeekFrom};
use std::time::Duration;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::time::timeout;

use super::{Job, Source, TransferHub, TransferState, storage::Staging, wire::*};

const OFFER_WAIT: Duration = Duration::from_secs(5);
const PREFIX_WAIT: Duration = Duration::from_secs(180);
const APPROVAL_AND_PREFIX: Duration = Duration::from_secs(250);
const SAVE_WAIT: Duration = Duration::from_secs(300);

pub(super) async fn offer(streams: &mut Streams) -> io::Result<FileOffer> {
    let mut tag = [0; 1];
    timeout(OFFER_WAIT, streams.recv.read_exact(&mut tag))
        .await?
        .map_err(io::Error::other)?;
    if tag != [STREAM_TAG_FILE_TRANSFER] {
        return Err(invalid("unknown auxiliary stream"));
    }
    let offer: FileOffer = streams.read_record(OFFER_WAIT).await?;
    offer.validate()?;
    Ok(offer)
}

async fn hash_prefix(job: &Job, file: &mut File, len: u64) -> io::Result<blake3::Hasher> {
    let mut hash = blake3::Hasher::new();
    file.seek(SeekFrom::Start(0)).await?;
    let mut buf = vec![0; CHUNK_BYTES];
    let mut remaining = len;
    while remaining > 0 {
        job.check()?;
        let n = remaining.min(CHUNK_BYTES as u64) as usize;
        file.read_exact(&mut buf[..n]).await?;
        hash.update(&buf[..n]);
        remaining -= n as u64;
    }
    Ok(hash)
}

pub(super) async fn send(job: &Job, source: Source) -> io::Result<()> {
    let mut file = match source {
        Source::Path(path) => File::open(path).await?,
        Source::Open(file) => File::from_std(file),
    };
    let meta = file.metadata().await?;
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return Err(invalid("select a regular file up to 4 GiB"));
    }
    let total = meta.len();
    job.view().total = total;
    let hash = hash_prefix(job, &mut file, total).await?.finalize();
    let offer = FileOffer {
        file_name: job.view().name.clone(),
        total_bytes: total,
        blake3_hex: *hash.as_bytes(),
    };
    job.check()?;
    job.view().state = TransferState::Waiting;
    let mut streams = Streams::new(bounded(job.session.conn.open_bi()).await?);
    bounded(streams.send.write_all(&[STREAM_TAG_FILE_TRANSFER])).await?;
    streams.send_record(&offer).await?;
    let accept: FileAccept = streams.read_record(APPROVAL_AND_PREFIX).await?;
    if accept.resume_offset > total || (total != 0 && accept.resume_offset == total) {
        return Err(invalid("invalid resume offset"));
    }
    job.view().state = TransferState::Hashing;
    let prefix = hash_prefix(job, &mut file, accept.resume_offset).await?;
    let offset = if prefix.finalize().as_bytes() == &accept.prefix_blake3 {
        accept.resume_offset
    } else {
        0
    };
    file.seek(SeekFrom::Start(offset)).await?;
    streams.send_record(&FileStart { offset }).await?;
    start_progress(job, offset);

    let mut sent = offset;
    let mut buf = vec![0; CHUNK_BYTES];
    while sent < total {
        let n = (total - sent).min(CHUNK_BYTES as u64) as usize;
        file.read_exact(&mut buf[..n]).await?;
        job.check()?;
        bounded(streams.send.write_all(&buf[..n])).await?;
        sent += n as u64;
        job.view().bytes = sent;
        tokio::task::yield_now().await;
    }
    job.check()?;
    streams.send.finish().map_err(io::Error::other)?;
    job.view().state = TransferState::Saving;
    let complete: FileComplete = streams.read_record(SAVE_WAIT).await?;
    // Remote text is not a trusted UI message.
    if !complete.ok {
        return Err(invalid("receiver rejected file data"));
    }
    Ok(())
}

fn start_progress(job: &Job, offset: u64) {
    let mut view = job.view();
    view.state = TransferState::Transferring;
    view.resumed = offset;
    view.bytes = offset;
}

pub(super) async fn receive(
    job: &Job,
    hub: &TransferHub,
    mut streams: Streams,
    offer: FileOffer,
) -> io::Result<()> {
    job.approval(&mut streams).await?;
    job.check()?;
    job.view().state = TransferState::Hashing;
    let stage = Staging::open(hub, job.session.guard.peer_id(), &offer).await?;
    let result = receive_data(job, &mut streams, stage, offer).await;
    let reply = FileComplete {
        ok: result.is_ok(),
        error: result.is_err().then(|| "file rejected".to_owned()),
    };
    // A missing ACK must not roll back a successfully committed file.
    if streams.send_record(&reply).await.is_ok() {
        let _ = streams.finish();
    }
    result
}

async fn receive_data(
    job: &Job,
    streams: &mut Streams,
    mut stage: Staging,
    offer: FileOffer,
) -> io::Result<()> {
    let mut hash = hash_prefix(job, &mut stage.file, stage.offset).await?;
    job.check()?;
    streams
        .send_record(&FileAccept {
            resume_offset: stage.offset,
            prefix_blake3: *hash.finalize().as_bytes(),
        })
        .await?;
    let start: FileStart = streams.read_record(PREFIX_WAIT).await?;
    if start.offset != stage.offset {
        if start.offset != 0 {
            return Err(invalid("invalid file start"));
        }
        stage.file.set_len(0).await?;
        stage.file.seek(SeekFrom::Start(0)).await?;
        hash.reset();
    }
    start_progress(job, start.offset);
    let mut received = start.offset;
    let mut buf = vec![0; CHUNK_BYTES];
    while let Some(n) = bounded(streams.recv.read(&mut buf)).await? {
        job.check()?;
        if n as u64 > offer.total_bytes - received {
            let _ = streams.recv.stop(iroh::endpoint::VarInt::from_u32(0x42));
            stage.discard().await?;
            return Err(invalid("file exceeds advertised size"));
        }
        stage.file.write_all(&buf[..n]).await?;
        hash.update(&buf[..n]);
        received += n as u64;
        job.view().bytes = received;
    }
    // Short or interrupted streams keep the verified-on-resume partial.
    stage.file.flush().await?;
    if received != offer.total_bytes {
        return Err(invalid("incomplete file"));
    }
    if hash.finalize().as_bytes() != &offer.blake3_hex {
        stage.discard().await?;
        return Err(invalid("file checksum mismatch"));
    }
    job.view().state = TransferState::Saving;
    stage.file.sync_all().await?;
    job.check()?;
    let published = stage.publish(job.id, offer.file_name).await?;
    job.view().name = published;
    Ok(())
}
