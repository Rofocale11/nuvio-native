use std::{
    error::Error,
    io,
    net::SocketAddr,
    num::NonZeroUsize,
    sync::Arc,
    time::{Duration, Instant},
};

use librqbit_core::{peer_id::generate_azereus_style, torrent_metainfo::torrent_from_bytes};
use seedpipe_discovery::{
    DhtSource, ManualSource, PeerSource, SourceCtx, TrackerSource, parse_magnet, resolve_metadata,
};
use seedpipe_wire::{Dialer, SocketSupervisor, TcpTransport};
use tracing_subscriber::{filter::Targets, fmt, prelude::*};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let input = args.next().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "usage: metadata <magnet-or-public-torrent-file> [peer-ip:port ...]",
        )
    })?;
    let peer_id = generate_azereus_style(*b"SP", (0, 1, 0, 0));
    let peers = args
        .map(|arg| arg.parse())
        .collect::<Result<Vec<SocketAddr>, _>>()?;
    let runs = std::env::var("SEEDPIPE_METADATA_RUNS")
        .ok()
        .map(|runs| runs.parse::<NonZeroUsize>())
        .transpose()?
        .unwrap_or(NonZeroUsize::MIN);

    let (info_hash, trackers, expected) = if input.starts_with("magnet:") {
        let magnet = parse_magnet(&input)?;
        let info_hash = magnet.as_id20().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "a v1 info hash is required")
        })?;
        (info_hash, magnet.trackers, None)
    } else {
        let descriptor = std::fs::read(input)?;
        let torrent = torrent_from_bytes(&descriptor)?;
        if torrent.info.data.private {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the metadata probe requires a public torrent",
            )
            .into());
        }
        let trackers = torrent
            .iter_announce()
            .filter_map(|bytes| std::str::from_utf8(bytes.as_ref()).ok().map(str::to_owned))
            .collect();
        (
            torrent.info_hash,
            trackers,
            Some(torrent.info.raw_bytes.as_ref().to_vec()),
        )
    };

    let mut sources: Vec<Arc<dyn PeerSource>> = Vec::new();
    let supervisor = SocketSupervisor::bind("[::]:0".parse()?).await?;
    let context = SourceCtx {
        peer_id,
        port: supervisor.local_addr().port(),
        stats: None,
    };
    if peers.is_empty() {
        let dht = DhtSource::bind("[::]:0".parse()?, peer_id, None).await?;
        sources.push(Arc::new(dht));
        let urls: Vec<_> = trackers
            .iter()
            .filter_map(|value| value.parse().ok())
            .collect();
        if !urls.is_empty() {
            sources.push(Arc::new(TrackerSource::new(urls).await?));
        }
    } else {
        sources.push(Arc::new(ManualSource::new(peers)));
    }

    let dialer = Dialer::desktop(Arc::new(TcpTransport), Some(supervisor.utp()));
    // A long-running daemon already has a bootstrapped DHT when a magnet arrives. Wait
    // this many seconds after binding, before timing starts, to measure that case.
    if let Ok(warmup) = std::env::var("SEEDPIPE_METADATA_WARMUP") {
        tokio::time::sleep(Duration::from_secs_f64(warmup.parse()?)).await;
    }
    if let Some(timings) = std::env::var_os("SEEDPIPE_METADATA_TIMINGS") {
        let level = if timings == "trace" {
            tracing::Level::TRACE
        } else {
            tracing::Level::DEBUG
        };
        tracing_subscriber::registry()
            .with(
                fmt::layer()
                    .with_timer(fmt::time::Uptime::default())
                    .with_writer(io::stderr)
                    .with_ansi(false)
                    .with_level(false)
                    .with_target(false)
                    .with_filter(Targets::new().with_target("seedpipe::metadata_timing", level)),
            )
            .try_init()?;
    }
    let mut first_error = None;
    for run in 1..=runs.get() {
        let start = Instant::now();
        tracing::debug!(target: "seedpipe::metadata_timing", stage = "start", run);
        let info = match resolve_metadata(
            info_hash,
            context.clone(),
            &sources,
            &dialer,
            Duration::from_secs(20),
        )
        .await
        {
            Ok(info) => info,
            Err(error) => {
                tracing::debug!(target: "seedpipe::metadata_timing", stage = "failed", run, %error);
                if runs.get() > 1 {
                    eprintln!("run {run} failed: {error}");
                }
                first_error.get_or_insert(error);
                continue;
            }
        };
        if expected.as_ref().is_some_and(|expected| expected != &info) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "metadata differs from the descriptor",
            )
            .into());
        }
        tracing::debug!(target: "seedpipe::metadata_timing", stage = "verified", run);
        println!(
            "verified {} bytes for {info_hash:?} in {:.3} s",
            info.len(),
            start.elapsed().as_secs_f64()
        );
    }
    first_error.map_or(Ok(()), |error| Err(error.into()))
}
