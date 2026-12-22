//! Sound-chip files rendered ahead of the output device by chipstream.

use std::io::{self, BufRead as _, BufReader, Read};
use std::num::NonZero;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use chipstream::metadata::{self, TrackMetadata, VgmMetadataLanguage};
use chipstream::sequencer::{
    Chip as ChipKind, MdxSequencer, MdxSequencerOptions, PlaybackOptions, S98Sequencer,
    S98SequencerOptions, VgmSequencer, VgmSequencerCheckpoint, VgmSequencerOptions, XgmSequencer,
    XgmSequencerOptions, measure_mdx_duration_frames, measure_s98_duration_frames,
    measure_vgm_duration_frames, measure_xgm_duration_frames,
};
use rodio::Source;
use rodio::source::SeekError;
use soundlog::mdx::compat::normalize_mdx_for_playback;
use soundlog::mdx::header::MdxHeader;
use soundlog::mdx::package::MdxPackage;
use soundlog::s98::S98Document;
use soundlog::xgm::XgmDocument;

const RATE: u32 = 44_100;
const CHUNK: usize = 1024;
const MAX_FILE: u64 = 64 * 1024 * 1024;
const MAX_CACHE_SAMPLES: usize = 64 * 1024 * 1024 / size_of::<f32>();
const PREFETCH_PAUSE: Duration = Duration::from_millis(2);

/// Whether this path names a supported sound-chip format.
pub fn supports(path: &Path) -> bool {
    format(path).is_some()
}

#[derive(Clone, Copy)]
enum Format {
    Vgm,
    Mdx,
    Xgm,
    S98,
}

fn format(path: &Path) -> Option<Format> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "vgm" | "vgz" => Some(Format::Vgm),
        "mdx" => Some(Format::Mdx),
        "xgm" | "xgz" => Some(Format::Xgm),
        "s98" => Some(Format::S98),
        _ => None,
    }
}

fn playback() -> PlaybackOptions {
    PlaybackOptions {
        loop_count: Some(2),
        fadeout: Some(Duration::from_secs(2)),
        ..Default::default()
    }
}

fn vgm_options() -> VgmSequencerOptions {
    VgmSequencerOptions {
        playback: playback(),
        loop_base: Some(0),
        loop_modifier: Some(0),
        ..Default::default()
    }
}

fn mdx_options() -> MdxSequencerOptions {
    MdxSequencerOptions {
        playback: playback(),
        ..Default::default()
    }
}

fn xgm_options() -> XgmSequencerOptions {
    XgmSequencerOptions {
        playback: playback(),
        ..Default::default()
    }
}

fn s98_options() -> S98SequencerOptions {
    S98SequencerOptions {
        playback: playback(),
        ..Default::default()
    }
}

/// Metadata and duration measured with the same loop and fade as playback.
pub struct Info {
    pub metadata: TrackMetadata,
    pub duration: Option<Duration>,
}

enum Input {
    Vgm(Vec<u8>),
    Mdx(Box<MdxPackage>),
    Xgm(Box<XgmDocument>),
    S98(S98Document),
}

impl Input {
    fn read(path: &Path) -> Result<Self> {
        let kind = format(path).context("unsupported sound-chip format")?;
        let file =
            std::fs::File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
        let mut file = BufReader::new(file);
        let compressed = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("vgz") || ext.eq_ignore_ascii_case("xgz"))
            || file.fill_buf()?.starts_with(&[0x1f, 0x8b]);
        let reader: Box<dyn Read> = if compressed {
            Box::new(flate2::read::MultiGzDecoder::new(file))
        } else {
            Box::new(file)
        };
        let mut bytes = Vec::new();
        reader.take(MAX_FILE + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_FILE {
            bail!("sound-chip file exceeds the 64 MiB limit");
        }
        Ok(match kind {
            Format::Vgm => Self::Vgm(bytes),
            Format::Mdx => {
                let normalized = normalize_mdx_for_playback(&bytes).map_err(|e| anyhow!("{e}"))?;
                let (header, _) = MdxHeader::parse(&normalized).map_err(|e| anyhow!("{e}"))?;
                let pdx = header
                    .pdx_name
                    .as_deref()
                    .map(|name| read_pdx(path, name))
                    .transpose()?;
                Self::Mdx(Box::new(
                    MdxPackage::parse(&normalized, pdx.as_deref()).map_err(|e| anyhow!("{e}"))?,
                ))
            }
            Format::Xgm => Self::Xgm(Box::new(
                XgmDocument::parse(&bytes).map_err(|e| anyhow!("{e}"))?,
            )),
            Format::S98 => Self::S98(S98Document::parse(&bytes).map_err(|e| anyhow!("{e}"))?),
        })
    }

    fn info(&self) -> Result<Info> {
        let (metadata, frames) = match self {
            Self::Vgm(bytes) => (
                metadata::probe_vgm_bytes(bytes).map_err(|e| anyhow!("{e}"))?,
                measure_vgm_duration_frames(bytes, RATE, vgm_options())
                    .map_err(|e| anyhow!("{e}"))?,
            ),
            Self::Mdx(package) => (
                TrackMetadata {
                    title: (!package.mdx.header.title.trim().is_empty())
                        .then(|| package.mdx.header.title.trim().to_owned()),
                    ..Default::default()
                },
                measure_mdx_duration_frames(package.as_ref().clone(), RATE, mdx_options())
                    .map_err(|e| anyhow!("{e}"))?,
            ),
            Self::Xgm(document) => (
                document
                    .tracks
                    .first()
                    .and_then(|track| track.gd3.as_ref())
                    .map(|gd3| TrackMetadata::from_gd3(gd3, VgmMetadataLanguage::English))
                    .unwrap_or_default(),
                measure_xgm_duration_frames(document.as_ref().clone(), RATE, xgm_options())
                    .map_err(|e| anyhow!("{e}"))?,
            ),
            Self::S98(document) => (
                TrackMetadata::from_s98(document).map_err(|e| anyhow!("{e}"))?,
                measure_s98_duration_frames(document.clone(), RATE, s98_options())
                    .map_err(|e| anyhow!("{e}"))?,
            ),
        };
        Ok(Info {
            metadata,
            duration: frames
                .finite_frames()
                .map(|frames| Duration::from_secs_f64(f64::from(frames) / f64::from(RATE))),
        })
    }

    fn player(self) -> Result<Player> {
        Ok(match self {
            Self::Vgm(bytes) => Player::Vgm(
                VgmSequencer::from_vgm(bytes, RATE, CHUNK, vgm_options())
                    .map_err(|e| anyhow!("{e}"))?,
            ),
            Self::Mdx(package) => Player::Mdx(
                MdxSequencer::new(*package, RATE, CHUNK, mdx_options())
                    .map_err(|e| anyhow!("{e}"))?,
            ),
            Self::Xgm(document) => Player::Xgm(
                XgmSequencer::new(*document, RATE, CHUNK, xgm_options())
                    .map_err(|e| anyhow!("{e}"))?,
            ),
            Self::S98(document) => Player::S98(
                S98Sequencer::new(document, RATE, CHUNK, s98_options())
                    .map_err(|e| anyhow!("{e}"))?,
            ),
        })
    }
}

fn read_pdx(path: &Path, name: &str) -> Result<Vec<u8>> {
    let name = name
        .rsplit(['/', '\\'])
        .next()
        .context("invalid PDX name")?;
    if name.is_empty() || name == "." || name == ".." {
        bail!("invalid PDX filename");
    }
    let name = if Path::new(name).extension().is_some() {
        name.to_owned()
    } else {
        format!("{name}.pdx")
    };
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let entries = std::fs::read_dir(dir).context("cannot read the MDX folder")?;
    let mut found = None;
    for entry in entries {
        let entry = entry.context("cannot read an MDX folder entry")?;
        if entry
            .file_name()
            .to_string_lossy()
            .eq_ignore_ascii_case(&name)
            && entry.metadata()?.is_file()
            && found.replace(entry.path()).is_some()
        {
            bail!("multiple matches for PDX {name}");
        }
    }
    let file =
        found.with_context(|| format!("cannot find PDX {name} beside {}", path.display()))?;
    let mut bytes = Vec::new();
    std::fs::File::open(file)?
        .take(MAX_FILE + 1)
        .read_to_end(&mut bytes)
        .context("cannot read PDX")?;
    if bytes.len() as u64 > MAX_FILE {
        bail!("PDX exceeds the 64 MiB limit");
    }
    Ok(bytes)
}

/// Reads sound-chip metadata without opening an audio device.
pub fn inspect(path: &Path) -> Result<Info> {
    Input::read(path)?.info()
}

enum Player {
    Vgm(VgmSequencer<'static>),
    Mdx(MdxSequencer<'static>),
    Xgm(XgmSequencer<'static>),
    S98(S98Sequencer<'static>),
}

impl Player {
    fn rhythm_rom(&mut self, path: &Path) -> Result<()> {
        let player: &mut VgmSequencer<'_> = match self {
            Self::Vgm(player) => player,
            Self::S98(player) => player,
            Self::Mdx(_) | Self::Xgm(_) => return Ok(()),
        };
        let instances: Vec<_> = player
            .chip_instances()
            .filter_map(|(chip, instance)| (chip == ChipKind::Ym2608).then_some(instance))
            .collect();
        if instances.is_empty() {
            return Ok(());
        }
        let rom = path.with_file_name("ym2608_adpcm_rom.bin");
        let file = match std::fs::File::open(&rom) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                log::warn!(
                    "playback: YM2608 rhythm ROM is missing beside {}",
                    path.display()
                );
                return Ok(());
            }
            Err(error) => {
                return Err(error).with_context(|| format!("cannot open {}", rom.display()));
            }
        };
        let mut bytes = Vec::new();
        file.take(MAX_FILE + 1)
            .read_to_end(&mut bytes)
            .context("cannot read YM2608 rhythm ROM")?;
        if bytes.is_empty() || bytes.len() as u64 > MAX_FILE {
            bail!("invalid YM2608 rhythm ROM size");
        }
        for instance in instances {
            player
                .set_ym2608_rhythm_rom(instance, &bytes)
                .map_err(|error| anyhow!("{error}"))?;
        }
        Ok(())
    }

    fn checkpoint(&mut self) -> Result<VgmSequencerCheckpoint> {
        match self {
            Self::Vgm(p) => p.checkpoint().map_err(|e| anyhow!("{e}")),
            Self::Mdx(p) => p.checkpoint().map_err(|e| anyhow!("{e}")),
            Self::Xgm(p) => p.checkpoint().map_err(|e| anyhow!("{e}")),
            Self::S98(p) => p.checkpoint().map_err(|e| anyhow!("{e}")),
        }
    }

    fn seek(&mut self, checkpoint: &VgmSequencerCheckpoint, frame: usize) -> Result<()> {
        match self {
            Self::Vgm(p) => p
                .seek_to_frame(checkpoint, frame)
                .map_err(|e| anyhow!("{e}")),
            Self::Mdx(p) => p
                .seek_to_frame(checkpoint, frame)
                .map_err(|e| anyhow!("{e}")),
            Self::Xgm(p) => p
                .seek_to_frame(checkpoint, frame)
                .map_err(|e| anyhow!("{e}")),
            Self::S98(p) => p
                .seek_to_frame(checkpoint, frame)
                .map_err(|e| anyhow!("{e}")),
        }
    }

    fn render(&mut self) -> Result<Option<Vec<f32>>> {
        let block = match self {
            Self::Vgm(p) => p.render().map_err(|e| anyhow!("{e}"))?,
            Self::Mdx(p) => p.render().map_err(|e| anyhow!("{e}"))?,
            Self::Xgm(p) => p.render().map_err(|e| anyhow!("{e}"))?,
            Self::S98(p) => p.render().map_err(|e| anyhow!("{e}"))?,
        };
        Ok(block.map(|block| block.frames().iter().flatten().copied().collect()))
    }
}

enum Command {
    Render,
    Seek(usize),
}

enum Reply {
    Samples(Option<Vec<f32>>),
    Sought,
}

/// A decoder whose non-Send sequencer remains on its own rendering thread.
pub struct Chip {
    commands: mpsc::Sender<Command>,
    replies: mpsc::Receiver<Result<Reply, String>>,
    samples: std::vec::IntoIter<f32>,
    duration: Option<Duration>,
    ended: bool,
    prefetch: Option<PathBuf>,
    cache: Arc<Mutex<Vec<f32>>>,
    cached_position: Option<usize>,
}

impl Chip {
    /// Opens and validates a sound-chip file away from the output callback.
    pub fn open(path: &Path) -> Result<Self> {
        let path = path.to_path_buf();
        let prefetch = path.clone();
        let (commands, requests) = mpsc::channel();
        let (responses, replies) = mpsc::sync_channel(1);
        let (ready, opened) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("chipstream".into())
            .spawn(move || {
                let setup = (|| {
                    let input = Input::read(&path)?;
                    let info = input.info()?;
                    let mut player = input.player()?;
                    player.rhythm_rom(&path)?;
                    let checkpoint = player.checkpoint()?;
                    Ok::<_, anyhow::Error>((info.duration, player, checkpoint))
                })();
                let (duration, mut player, checkpoint) = match setup {
                    Ok(setup) => setup,
                    Err(error) => {
                        let _ = ready.send(Err(format!("{error:#}")));
                        return;
                    }
                };
                if ready.send(Ok(duration)).is_err() {
                    return;
                }
                while let Ok(command) = requests.recv() {
                    let result = match command {
                        Command::Render => player.render().map(Reply::Samples),
                        Command::Seek(frame) => {
                            player.seek(&checkpoint, frame).map(|()| Reply::Sought)
                        }
                    };
                    if responses
                        .send(result.map_err(|error| format!("{error:#}")))
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .context("cannot start sound-chip renderer")?;
        let duration = opened
            .recv()
            .context("sound-chip renderer stopped during opening")?
            .map_err(|error| anyhow!("{error}"))?;
        Ok(Self {
            commands,
            replies,
            samples: Vec::new().into_iter(),
            duration,
            ended: false,
            prefetch: Some(prefetch),
            cache: Arc::new(Mutex::new(Vec::new())),
            cached_position: None,
        })
    }

    fn start_prefetch(&mut self) {
        let Some(path) = self.prefetch.take() else {
            return;
        };
        let cache = Arc::downgrade(&self.cache);
        let result = std::thread::Builder::new()
            .name("chipstream-prefetch".into())
            .spawn(move || {
                let result = (|| -> Result<()> {
                    let mut player = Input::read(&path)?.player()?;
                    player.rhythm_rom(&path)?;
                    while let Some(cache) = cache.upgrade() {
                        let Some(samples) = player.render()? else {
                            break;
                        };
                        let mut cached = cache.lock().map_err(|e| anyhow!("{e}"))?;
                        let remaining = MAX_CACHE_SAMPLES - cached.len();
                        let count = remaining.min(samples.len());
                        if cached.capacity() < cached.len() + count {
                            let capacity = (cached.capacity().max(CHUNK * 2) * 2)
                                .min(MAX_CACHE_SAMPLES)
                                .max(cached.len() + count);
                            let additional = capacity - cached.len();
                            cached.reserve_exact(additional);
                        }
                        cached.extend_from_slice(&samples[..count]);
                        if count < samples.len() || cached.len() == MAX_CACHE_SAMPLES {
                            break;
                        }
                        drop(cached);
                        drop(cache);
                        std::thread::sleep(PREFETCH_PAUSE);
                    }
                    Ok(())
                })();
                if let Err(error) = result {
                    log::warn!("playback: sound-chip prefetch failed: {error:#}");
                }
            });
        if let Err(error) = result {
            log::warn!("playback: cannot start sound-chip prefetch: {error}");
        }
    }

    fn seek_player(&self, frame: usize) -> Result<()> {
        self.request(Command::Seek(frame))
            .and_then(|reply| match reply {
                Reply::Sought => Ok(()),
                Reply::Samples(_) => Err(anyhow!("unexpected sound-chip render response")),
            })
    }

    fn request(&self, command: Command) -> Result<Reply> {
        self.commands
            .send(command)
            .context("sound-chip renderer stopped")?;
        self.replies
            .recv()
            .context("sound-chip renderer stopped")?
            .map_err(|error| anyhow!("{error}"))
    }
}

impl Iterator for Chip {
    type Item = f32;

    fn next(&mut self) -> Option<Self::Item> {
        self.start_prefetch();
        if let Some(sample) = self.samples.next() {
            return Some(sample);
        }
        if self.ended {
            return None;
        }
        if let Some(position) = self.cached_position {
            let samples = match self.cache.lock() {
                Ok(cache) if position < cache.len() => {
                    let end = cache.len().min(position.saturating_add(CHUNK * 2));
                    Some(cache[position..end].to_vec())
                }
                Ok(_) => None,
                Err(error) => {
                    log::error!("playback: sound-chip cache unavailable: {error}");
                    None
                }
            };
            if let Some(samples) = samples {
                self.cached_position = Some(position + samples.len());
                self.samples = samples.into_iter();
                return self.samples.next();
            }
            if let Err(error) = self.seek_player(position / 2) {
                log::error!("playback: sound-chip seek failed: {error:#}");
                self.ended = true;
                return None;
            }
            self.cached_position = None;
        }
        match self.request(Command::Render) {
            Ok(Reply::Samples(Some(samples))) => {
                self.samples = samples.into_iter();
                self.samples.next()
            }
            Ok(Reply::Samples(None)) => {
                self.ended = true;
                None
            }
            Ok(Reply::Sought) => {
                log::error!("playback: unexpected sound-chip seek response");
                self.ended = true;
                None
            }
            Err(error) => {
                log::error!("playback: sound-chip rendering failed: {error:#}");
                self.ended = true;
                None
            }
        }
    }
}

impl Source for Chip {
    fn current_span_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> rodio::ChannelCount {
        NonZero::new(2).unwrap()
    }
    fn sample_rate(&self) -> rodio::SampleRate {
        NonZero::new(RATE).unwrap()
    }
    fn total_duration(&self) -> Option<Duration> {
        self.duration
    }

    fn try_seek(&mut self, position: Duration) -> Result<(), SeekError> {
        let frames = position.as_secs_f64() * f64::from(RATE);
        let result = if frames > (usize::MAX / 2) as f64 {
            Err(anyhow!("sound-chip seek position is too large"))
        } else {
            let frame = frames as usize;
            let position = frame * 2;
            let cached = match self.cache.lock() {
                Ok(cache) => position < cache.len(),
                Err(error) => {
                    log::error!("playback: sound-chip cache unavailable: {error}");
                    false
                }
            };
            if cached {
                self.cached_position = Some(position);
                Ok(())
            } else {
                self.seek_player(frame).map(|()| {
                    self.cached_position = None;
                })
            }
        };
        result.map_err(|error| SeekError::Other(Arc::new(io::Error::other(error.to_string()))))?;
        self.samples = Vec::new().into_iter();
        self.ended = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use flate2::{Compression, write::GzEncoder};
    use soundlog::chip::{Chip as LogChip, Ym2608Spec};
    use soundlog::mdx::command::{MdxCommand, MdxRelativeOffset, MdxRest};
    use soundlog::mdx::document::MdxBuilder;
    use soundlog::mdx::pdx::PdxBuilder;
    use soundlog::s98::{S98Builder, S98Command, S98Header, S98Version};
    use soundlog::vgm::{
        VgmBuilder,
        command::{Instance, WaitSamples},
    };
    use soundlog::xgm::{XgmBuilder, XgmCommand, XgmTiming, XgmTrack};

    use super::*;

    fn wait_for_cache(decoder: &Chip, count: usize) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while decoder.cache.lock().unwrap().len() < count {
            assert!(std::time::Instant::now() < deadline, "prefetch timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn samples(path: &Path) -> Vec<f32> {
        let mut decoder = Chip::open(path).unwrap();
        decoder.prefetch = None;
        let duration = decoder.total_duration().unwrap();
        let samples: Vec<_> = decoder.collect();
        assert_eq!(
            samples.len(),
            (duration.as_secs_f64() * f64::from(RATE)).round() as usize * 2
        );
        if samples.len() > 4096 {
            let mut decoder = Chip::open(path).unwrap();
            decoder.try_seek(Duration::from_millis(10)).unwrap();
            assert_eq!(
                decoder.take(2048).collect::<Vec<_>>(),
                samples[882..882 + 2048]
            );
            let mut decoder = Chip::open(path).unwrap();
            assert_eq!(decoder.next(), Some(samples[0]));
            wait_for_cache(&decoder, 882 + 2048);
            decoder.try_seek(Duration::from_millis(10)).unwrap();
            assert_eq!(decoder.cached_position, Some(882));
            assert_eq!(
                decoder.take(2048).collect::<Vec<_>>(),
                samples[882..882 + 2048]
            );
        }
        samples
    }

    #[test]
    fn vgm_and_vgz_loop_fade_and_seek() {
        let dir = tempfile::tempdir().unwrap();
        let mut builder = VgmBuilder::new();
        builder.add_vgm_command(WaitSamples(4410));
        builder.set_loop_index(0);
        let mut document = builder.finalize();
        document.header.loop_base = 1;
        document.header.loop_modifier = 0x20;
        let bytes: Vec<u8> = document.try_into().unwrap();
        let vgm = dir.path().join("song.vgm");
        std::fs::write(&vgm, &bytes).unwrap();
        let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
        gzip.write_all(&bytes).unwrap();
        let vgz = dir.path().join("song.VGZ");
        std::fs::write(&vgz, gzip.finish().unwrap()).unwrap();

        let original = samples(&vgm);
        assert_eq!(original.len(), (4410 * 2 + 88_200) * 2);
        assert_eq!(samples(&vgz), original);
        let mut decoder = Chip::open(&vgz).unwrap();
        decoder.try_seek(Duration::from_millis(100)).unwrap();
        assert_eq!(
            decoder.take(4096).collect::<Vec<_>>(),
            original[8820..8820 + 4096]
        );
    }

    #[test]
    fn prefetch_serves_seeks_and_stops_when_decoder_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let mut xgm = XgmBuilder::new(XgmTiming::Ntsc);
        xgm.add_track(XgmTrack {
            commands: vec![
                XgmCommand::Psg(vec![0x84, 0x10, 0x90]),
                XgmCommand::Frame,
                XgmCommand::Loop(1),
            ],
            gd3: None,
        });
        let path = dir.path().join("song.xgm");
        std::fs::write(&path, xgm.finalize().unwrap().to_bytes().unwrap()).unwrap();

        let mut reference = Chip::open(&path).unwrap();
        reference.prefetch = None;
        let original: Vec<_> = reference.take(40_000).collect();
        assert!(original.iter().any(|sample| *sample != 0.0));

        let mut decoder = Chip::open(&path).unwrap();
        assert_eq!(decoder.next(), Some(original[0]));
        wait_for_cache(&decoder, 30_000);
        decoder.try_seek(Duration::from_millis(100)).unwrap();
        assert_eq!(decoder.cached_position, Some(8820));
        assert_eq!(
            decoder.by_ref().take(4096).collect::<Vec<_>>(),
            original[8820..8820 + 4096]
        );
        while decoder.next().is_some() {}
        decoder.try_seek(Duration::from_millis(100)).unwrap();
        assert_eq!(decoder.cached_position, Some(8820));
        assert_eq!(
            decoder.by_ref().take(4096).collect::<Vec<_>>(),
            original[8820..8820 + 4096]
        );
        let cache = Arc::downgrade(&decoder.cache);
        drop(decoder);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while cache.upgrade().is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "prefetch did not stop"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn cached_audio_transitions_to_uncached_playback() {
        let dir = tempfile::tempdir().unwrap();
        let mut xgm = XgmBuilder::new(XgmTiming::Ntsc);
        xgm.add_track(XgmTrack {
            commands: vec![
                XgmCommand::Psg(vec![0x84, 0x10, 0x90]),
                XgmCommand::Frame,
                XgmCommand::Loop(1),
            ],
            gd3: None,
        });
        let path = dir.path().join("song.xgm");
        std::fs::write(&path, xgm.finalize().unwrap().to_bytes().unwrap()).unwrap();
        let mut reference = Chip::open(&path).unwrap();
        reference.prefetch = None;
        let original: Vec<_> = reference.take(40_000).collect();

        let mut decoder = Chip::open(&path).unwrap();
        decoder.prefetch = None;
        decoder
            .cache
            .lock()
            .unwrap()
            .extend_from_slice(&original[..4096]);
        decoder.try_seek(Duration::from_millis(40)).unwrap();
        assert_eq!(decoder.cached_position, Some(3528));
        assert_eq!(
            decoder.by_ref().take(4096).collect::<Vec<_>>(),
            original[3528..3528 + 4096]
        );
        assert_eq!(decoder.cached_position, None);
        decoder.try_seek(Duration::from_millis(100)).unwrap();
        assert_eq!(decoder.cached_position, None);
        assert_eq!(
            decoder.take(4096).collect::<Vec<_>>(),
            original[8820..8820 + 4096]
        );
    }

    #[test]
    fn mdx_xgm_xgz_and_s98_render() {
        let dir = tempfile::tempdir().unwrap();
        let mut mdx = MdxBuilder::new();
        mdx.add_mdx_command(0, MdxRest { ticks: 1 })
            .add_mdx_command(
                0,
                MdxCommand::EndOfTrackLoop(MdxRelativeOffset {
                    opcode: 0xf1,
                    offset: -4,
                }),
            );
        let path = dir.path().join("song.mdx");
        std::fs::write(&path, mdx.finalize().unwrap().to_bytes().unwrap()).unwrap();
        assert!(samples(&path).len() > 2 * RATE as usize * 2);

        let mut xgm = XgmBuilder::new(XgmTiming::Ntsc);
        xgm.add_track(XgmTrack {
            commands: vec![
                XgmCommand::Psg(vec![0x84, 0x10, 0x90]),
                XgmCommand::Frame,
                XgmCommand::Loop(1),
            ],
            gd3: None,
        });
        let bytes = xgm.finalize().unwrap().to_bytes().unwrap();
        let path = dir.path().join("song.xgm");
        std::fs::write(&path, &bytes).unwrap();
        let original = samples(&path);
        assert!(original.iter().any(|sample| *sample != 0.0));
        let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
        gzip.write_all(&bytes).unwrap();
        let path = dir.path().join("song.xgz");
        std::fs::write(&path, gzip.finish().unwrap()).unwrap();
        assert_eq!(samples(&path), original);

        let mut s98 = S98Builder::new(S98Header::new(S98Version::V3));
        s98.push(S98Command::Wait(1)).mark_loop();
        s98.push(S98Command::Wait(1));
        let path = dir.path().join("song.s98");
        std::fs::write(&path, s98.finalize().unwrap().to_bytes().unwrap()).unwrap();
        assert!(!samples(&path).is_empty());
    }

    #[test]
    fn missing_pdx_and_invalid_input_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let mut mdx = MdxBuilder::new();
        mdx.set_pdx_name(Some("SAMPLE"));
        let path = dir.path().join("song.mdx");
        std::fs::write(&path, mdx.finalize().unwrap().to_bytes().unwrap()).unwrap();
        assert!(Chip::open(&path).err().unwrap().to_string().contains("PDX"));
        let pdx = PdxBuilder::new().finalize().to_bytes();
        std::fs::write(dir.path().join("sample.PDX"), pdx).unwrap();
        assert!(Chip::open(&path).is_ok());
        std::fs::write(&path, b"broken").unwrap();
        assert!(Chip::open(&path).is_err());
    }

    #[test]
    fn ym2608_rhythm_uses_the_companion_rom() {
        let dir = tempfile::tempdir().unwrap();
        let mut builder = VgmBuilder::new();
        builder.register_chip(LogChip::Ym2608, Instance::Primary, 8_000_000);
        for (register, value) in [(0x11, 0x3f), (0x18, 0xdf), (0x10, 0x01)] {
            builder.add_chip_write(
                Instance::Primary,
                Ym2608Spec {
                    port: 0,
                    register,
                    value,
                },
            );
        }
        builder.add_vgm_command(WaitSamples(4410));
        let bytes: Vec<u8> = builder.finalize().try_into().unwrap();
        let path = dir.path().join("song.vgm");
        std::fs::write(&path, bytes).unwrap();
        std::fs::write(dir.path().join("ym2608_adpcm_rom.bin"), [0x77; 8192]).unwrap();
        assert!(samples(&path).iter().any(|sample| sample.abs() > 0.001));
    }
}
