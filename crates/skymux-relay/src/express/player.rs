//! Plays a site's video as a small copy, made while it is being watched.
//!
//! The relay loads the file in parts through its egress policy and hands them to `ffmpeg`, which
//! runs in the [`jail`](super::jail) because it reads a stranger's file. What comes out goes straight
//! to the reader. Nothing is stored, and the relay makes no more than a little ahead of the reader.

use super::jail::{self, Files, Jailed};
use super::loader::{Loader, Response};
use super::reply::{send_reply, too_busy};
use crate::config::RelayConfig;
use crate::edge::OriginFetcher;
use crate::owner::Owner;
use anyhow::{bail, ensure, Context, Result};
use bytes::Bytes;
use skymux_proto::express::{ExpressReply, ExpressRequest, VIDEO};
use skymux_proto::session::SendHalf;
use skymux_proto::MAX_CHUNK_LEN;
use std::io::{PipeReader, PipeWriter};
use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::pipe;
use tracing::{debug, info, warn};
use url::Url;

/// How much of a video is loaded at once.
const PART_BYTES: usize = 1024 * 1024;
const PART_TIME: Duration = Duration::from_secs(15);
/// Longest time without anything new from `ffmpeg`.
const STALL_TIME: Duration = Duration::from_secs(30);
/// How long a reader may pause before the relay gives the place to someone else.
const PAUSE_TIME: Duration = Duration::from_secs(10 * 60);
const MAX_PLAY_TIME: Duration = Duration::from_secs(4 * 60 * 60);
const CHECK_TIME: Duration = Duration::from_secs(10);
/// Copies one person can have in progress. A second one lets the next video start while the last
/// one ends.
const MAX_PER_OWNER: usize = 2;
/// How WebM starts.
const WEBM_START: [u8; 4] = [0x1a, 0x45, 0xdf, 0xa3];

/// Small enough for 0.36 Mbps, with 15 pictures a second. People and places stay easy to see, and
/// small text does not. A copy keeps about 0.7 of a core busy.
const OUTPUT: [&str; 34] = [
    "-map",
    "0:v:0",
    "-map",
    "0:a:0?",
    "-vf",
    "scale=w='min(640,iw)':h='min(640,ih)':force_original_aspect_ratio=decrease:force_divisible_by=2,fps=15",
    "-pix_fmt",
    "yuv420p",
    "-c:v",
    "libsvtav1",
    "-preset",
    "8",
    "-crf",
    "40",
    "-maxrate",
    "110k",
    "-bufsize",
    "220k",
    "-g",
    "150",
    "-svtav1-params",
    "lp=1",
    "-c:a",
    "libopus",
    "-b:a",
    "16k",
    "-ac",
    "1",
    "-f",
    "webm",
    "-live",
    "1",
    "-cluster_time_limit",
    "1000",
];

/// Reads a site's file. It can open nothing but its pipes.
const INPUT: [&str; 10] = [
    "-protocol_whitelist",
    "pipe",
    "-format_whitelist",
    "mov,matroska",
    // No faster than this once there is a little in hand, so that a video that is closed early does
    // not cost the relay all of it.
    "-readrate",
    "1.1",
    "-readrate_initial_burst",
    "15",
    "-i",
    "pipe:3",
];

/// Stands in for a site's file when the relay checks `ffmpeg`.
const TEST_INPUT: [&str; 10] = [
    "-f",
    "lavfi",
    "-i",
    "testsrc=duration=0.4",
    "-f",
    "lavfi",
    "-i",
    "anullsrc",
    "-t",
    "0.4",
];

/// The people who are watching.
static WATCHING: Mutex<Vec<Owner>> = Mutex::new(Vec::new());

fn watching() -> MutexGuard<'static, Vec<Owner>> {
    WATCHING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A place among those who are watching, given back when dropped.
struct Seat(Owner);

impl Seat {
    fn take(owner: &Owner) -> Option<Self> {
        let mut watching = watching();
        let own = watching.iter().filter(|other| *other == owner).count();
        if own >= MAX_PER_OWNER || watching.len() >= jail::places() {
            return None;
        }
        watching.push(owner.clone());
        Some(Self(owner.clone()))
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        let mut watching = watching();
        if let Some(at) = watching.iter().position(|owner| *owner == self.0) {
            watching.swap_remove(at);
        }
    }
}

struct Encoder {
    /// First, so that it ends before its pipes close.
    _jailed: Jailed,
    input: pipe::Sender,
    output: pipe::Receiver,
}

async fn start(program: &Path, input: &[&str]) -> Result<Encoder> {
    let (their_input, input_pipe): (PipeReader, PipeWriter) = std::io::pipe()?;
    let (output, their_output) = std::io::pipe()?;
    let args = ["-v", "quiet", "-nostdin"].iter().chain(input);
    let args = args.chain(&OUTPUT).chain(&["pipe:4"]);
    let args: Vec<String> = args.map(ToString::to_string).collect();
    let (program, folder) = (program.to_path_buf(), jail::new_folder()?);
    let jailed = tokio::task::spawn_blocking(move || {
        Jailed::start(
            &program,
            &args,
            folder,
            their_input,
            their_output,
            Files::ReadOnly,
        )
    });
    Ok(Encoder {
        _jailed: jailed.await??,
        input: pipe::Sender::from_owned_fd(OwnedFd::from(input_pipe))?,
        output: pipe::Receiver::from_owned_fd(OwnedFd::from(output))?,
    })
}

/// Check that `express_video_encoder` starts, is confined and makes a video, and take it out of the
/// settings if not.
pub(super) async fn prepare(mut config: RelayConfig) -> RelayConfig {
    let Some(program) = &config.express_video_encoder else {
        return config;
    };
    let check = async {
        let mut encoder = start(program, &TEST_INPUT).await?;
        let mut video = Vec::new();
        encoder.output.read_to_end(&mut video).await?;
        ensure!(video.starts_with(&WEBM_START), "it made no video");
        Ok(())
    };
    let checked = tokio::time::timeout(CHECK_TIME, check).await;
    match checked.unwrap_or_else(|_| Err(anyhow::anyhow!("it took too long"))) {
        Ok(()) => info!("Express can play videos"),
        Err(e) => {
            warn!(
                "Express cannot play videos: {e:#}. It needs an ffmpeg 6.1 or later with \
                 libsvtav1 and libopus"
            );
            config.express_video_encoder = None;
        }
    }
    config
}

/// Part of a site's file.
struct Part {
    body: Bytes,
    /// Length of the whole file.
    total: usize,
}

/// Load the part of the file that starts at `at`. Returns where the file is now.
async fn load_part(loader: &Loader, url: Url, at: usize) -> Result<(Url, Part), String> {
    let mut loader = loader.clone();
    let end = at + PART_BYTES - 1;
    let range = ("Range".to_string(), format!("bytes={at}-{end}"));
    loader.headers.push(range);
    let loaded = tokio::time::timeout(PART_TIME, loader.load(url, PART_BYTES * 2)).await;
    let (url, resp) = loaded.map_err(|_| "The site took too long to answer.")??;
    let part = read_part(resp, at).ok_or("The site did not send the video.")?;
    Ok((url, part))
}

fn read_part(resp: Response, at: usize) -> Option<Part> {
    let total = match resp.status {
        206 => {
            let range = resp.header("content-range").strip_prefix("bytes ")?;
            let (range, total) = range.split_once('/')?;
            let start = range.split_once('-')?.0.parse::<usize>().ok()?;
            (start == at).then(|| total.parse().ok())??
        }
        // The whole file, because it is short or the site cannot send parts.
        200 if at == 0 => resp.body.len(),
        _ => return None,
    };
    let body = resp.body;
    (!body.is_empty()).then_some(Part { body, total })
}

/// Hand the file to `input`, starting with `part`.
async fn feed(mut input: pipe::Sender, loader: &Loader, mut url: Url, part: Part) -> Result<()> {
    let total = part.total;
    let mut body = part.body;
    let mut at = 0;
    loop {
        input.write_all(&body).await?;
        at += body.len();
        if at >= total {
            return Ok(());
        }
        let loaded = load_part(loader, url, at).await;
        let (now, part) = loaded.map_err(anyhow::Error::msg)?;
        ensure!(part.total == total, "the file changed");
        (url, body) = (now, part.body);
    }
}

/// Send what `output` brings, at the pace of the reader. Returns whether there was anything.
async fn send(out: &SendHalf, mut output: pipe::Receiver) -> Result<bool> {
    let mut chunk = vec![0; MAX_CHUNK_LEN - 1];
    let mut started = false;
    loop {
        let ready = tokio::time::timeout(PAUSE_TIME, out.ready()).await;
        ready.context("the reader paused for too long")?;
        let read = tokio::time::timeout(STALL_TIME, output.read(&mut chunk)).await;
        let n = read.context("the video stopped")??;
        if n == 0 {
            return Ok(started);
        }
        let start: &[u8] = if started { &[] } else { &[VIDEO] };
        out.write([start, &chunk[..n]].concat().into())?;
        started = true;
    }
}

/// Send a small copy of the video at the request's address.
pub(super) async fn play(
    out: &SendHalf,
    request: ExpressRequest,
    origin: OriginFetcher,
    owner: Owner,
) -> Result<()> {
    let reply = |reply: ExpressReply| async move { send_reply(&mut &*out, &reply).await };
    let failed = |reason: &str| ExpressReply::Failed {
        reason: reason.to_string(),
    };
    let Some(program) = origin.config.express_video_encoder.clone() else {
        return reply(ExpressReply::TurnedOff).await;
    };
    let Some(_seat) = Seat::take(&owner) else {
        return reply(too_busy()).await;
    };
    let Ok(url) = Url::parse(&request.url) else {
        return reply(failed("That address is not valid.")).await;
    };
    let loader = Loader::new(
        origin,
        request.user_agent,
        request.accept_language,
        "video/*,*/*;q=0.8",
    );
    let play = async {
        let (url, part) = match load_part(&loader, url, 0).await {
            Ok(loaded) => loaded,
            Err(reason) => return reply(failed(&reason)).await,
        };
        let encoder = start(&program, &INPUT).await?;
        let feed = async {
            // Whatever was loaded still plays. The input closes with this, which ends the copy.
            if let Err(e) = feed(encoder.input, &loader, url, part).await {
                debug!("a video was not read to its end: {e:#}");
            }
        };
        let (sent, ()) = tokio::join!(send(out, encoder.output), feed);
        if !sent? {
            return reply(failed("The SkyMux server cannot read this video.")).await;
        }
        Ok(())
    };
    tokio::select! {
        played = play => played,
        () = out.closed() => bail!("nobody is watching"),
        () = tokio::time::sleep(MAX_PLAY_TIME) => bail!("the video is too long"),
    }
}
