use anyhow::{anyhow, Context, Result};
use ffmpeg::{codec, format, frame, media, software, ChannelLayout};
use ffmpeg_next as ffmpeg;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Once,
};
use tokio_util::sync::CancellationToken;

static FFMPEG_INIT: Once = Once::new();
const PCM_SAMPLE_BYTES: usize = size_of::<i16>();

/// A downloaded recording belongs to every worker still using it. Cancelling
/// an async caller must not remove input while a blocking decoder is running.
#[derive(Clone)]
pub struct TemporaryVoice(Arc<VoiceFiles>);

struct VoiceFiles {
    directory: PathBuf,
    audio: PathBuf,
}

impl Drop for VoiceFiles {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.directory) {
            if error.kind() != std::io::ErrorKind::NotFound {
                log::warn!("Cannot clean up temporary voice recording: {error}");
            }
        }
    }
}

impl TemporaryVoice {
    pub async fn create(user_id: u64) -> Result<(Self, tokio::fs::File)> {
        let (owner, file) = tokio::task::spawn_blocking(move || {
            static SEQUENCE: AtomicU64 = AtomicU64::new(0);
            let directory = std::env::temp_dir().join(format!(
                "telegram_ha_bot_voice_{}_{}_{}_{}",
                user_id,
                std::process::id(),
                chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default(),
                SEQUENCE.fetch_add(1, Ordering::Relaxed),
            ));
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(&directory)?;
            let owner = Self(Arc::new(VoiceFiles {
                audio: directory.join("audio.oga"),
                directory,
            }));
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(owner.path())?;
            Ok::<_, anyhow::Error>((owner, file))
        })
        .await
        .context("Не удалось создать временный voice-файл")??;
        Ok((owner, tokio::fs::File::from_std(file)))
    }

    pub fn path(&self) -> &Path {
        &self.0.audio
    }

    async fn with_path_blocking<T: Send + 'static>(
        self,
        operation: impl FnOnce(&Path) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        tokio::task::spawn_blocking(move || operation(self.path()))
            .await
            .context("Не удалось запустить декодирование аудио")?
    }
}

pub async fn decode_audio_file_to_pcm_mono(
    file: TemporaryVoice,
    sample_rate: u32,
    max_duration_s: u32,
    cancel: &CancellationToken,
) -> Result<Vec<u8>> {
    anyhow::ensure!(
        crate::options::VOICE_PCM_SAMPLE_RATE.contains(&sample_rate),
        "Неподдерживаемая частота PCM"
    );
    anyhow::ensure!(
        (1..=crate::options::VOICE_MAX_DURATION_S).contains(&max_duration_s),
        "Неподдерживаемый предел длительности voice"
    );
    let cancel = cancel.child_token();
    let _cancel_on_drop = cancel.clone().drop_guard();
    file.with_path_blocking(move |path| {
        decode_audio_file_to_pcm_mono_blocking(path, sample_rate, max_duration_s, &cancel)
    })
    .await
}

fn init_ffmpeg() {
    FFMPEG_INIT.call_once(|| {
        ffmpeg::init().expect("ffmpeg init failed");
        ffmpeg::log::set_level(ffmpeg::log::Level::Warning);
    });
}

fn decode_audio_file_to_pcm_mono_blocking(
    path: &Path,
    sample_rate: u32,
    max_duration_s: u32,
    cancel: &CancellationToken,
) -> Result<Vec<u8>> {
    anyhow::ensure!(!cancel.is_cancelled(), "Декодирование voice отменено");
    init_ffmpeg();

    let mut input_ctx = format::input(path).with_context(|| "Не удалось открыть voice-файл")?;
    let input_stream = input_ctx
        .streams()
        .best(media::Type::Audio)
        .context("В voice-файле нет аудио дорожки")?;
    let stream_index = input_stream.index();

    let context_decoder = codec::context::Context::from_parameters(input_stream.parameters())
        .context("Не удалось создать audio decoder context")?;
    let mut decoder = context_decoder
        .decoder()
        .audio()
        .context("Не удалось открыть audio decoder")?;

    let in_layout = if decoder.channel_layout().is_empty() {
        ChannelLayout::default(i32::from(decoder.channels()))
    } else {
        decoder.channel_layout()
    };
    let out_layout = ChannelLayout::MONO;
    let out_format = ffmpeg::format::Sample::I16(ffmpeg::format::sample::Type::Packed);
    let mut resampler = software::resampling::Context::get(
        decoder.format(),
        in_layout,
        decoder.rate(),
        out_format,
        out_layout,
        sample_rate,
    )
    .context("Не удалось создать audio resampler")?;

    let mut pcm = PcmOutput {
        bytes: Vec::new(),
        limit: usize::try_from(u64::from(sample_rate) * u64::from(max_duration_s))?
            * PCM_SAMPLE_BYTES,
        remaining_input_samples: u64::from(decoder.rate()) * u64::from(max_duration_s),
        cancel,
    };
    let mut decoded = frame::Audio::empty();
    let mut converted = frame::Audio::empty();

    loop {
        pcm.check_cancelled()?;
        let mut packet = ffmpeg::Packet::empty();
        match packet.read(&mut input_ctx) {
            Ok(()) => {}
            Err(ffmpeg::Error::Eof) => break,
            Err(ffmpeg::Error::InvalidData) => continue,
            Err(error) => return Err(error).context("Не удалось прочитать audio packet"),
        }
        if packet.stream() != stream_index {
            continue;
        }

        decoder
            .send_packet(&packet)
            .context("Не удалось отправить audio packet в decoder")?;
        receive_audio_frames(
            &mut decoder,
            &mut resampler,
            &mut decoded,
            &mut converted,
            &mut pcm,
        )?;
    }

    decoder.send_eof().ok();
    receive_audio_frames(
        &mut decoder,
        &mut resampler,
        &mut decoded,
        &mut converted,
        &mut pcm,
    )?;
    while converted.planes() != 0 {
        pcm.check_cancelled()?;
        reset_output_capacity(&mut converted);
        let delay = resampler
            .flush(&mut converted)
            .context("Не удалось завершить конвертацию аудио в PCM")?;
        pcm.append(&converted)?;
        if delay.is_none() || converted.samples() == 0 {
            break;
        }
    }

    pcm.check_cancelled()?;
    if pcm.bytes.is_empty() {
        return Err(anyhow!("STT получил пустой PCM после декодирования"));
    }

    Ok(pcm.bytes)
}

fn receive_audio_frames(
    decoder: &mut ffmpeg::decoder::Audio,
    resampler: &mut software::resampling::Context,
    decoded: &mut frame::Audio,
    converted: &mut frame::Audio,
    pcm: &mut PcmOutput<'_>,
) -> Result<()> {
    loop {
        pcm.check_cancelled()?;
        if decoder.receive_frame(decoded).is_err() {
            return Ok(());
        }
        // Some formats report a channel count without naming the layout.
        // Match those frames to the same default used to configure resampling.
        let input_layout = resampler.input().channel_layout;
        if decoded.channel_layout().is_empty()
            && i32::from(decoded.channels()) == input_layout.channels()
        {
            decoded.set_channel_layout(input_layout);
        }
        // A resampler can buffer input before producing output. Bound that
        // input by its own sample clock as well as bounding the PCM bytes.
        pcm.remaining_input_samples = pcm
            .remaining_input_samples
            .checked_sub(u64::try_from(decoded.samples())?)
            .context("Voice превышает настроенный предел длительности")?;
        reset_output_capacity(converted);
        resampler
            .run(decoded, converted)
            .context("Не удалось конвертировать аудио в PCM")?;
        pcm.append(converted)?;
    }
}

fn reset_output_capacity(frame: &mut frame::Audio) {
    if frame.planes() != 0 {
        // swr_convert_frame sets nb_samples to the number written. Restore the
        // allocated capacity before reusing this packed mono output plane.
        frame.set_samples(frame.data(0).len() / PCM_SAMPLE_BYTES);
    }
}

struct PcmOutput<'a> {
    bytes: Vec<u8>,
    limit: usize,
    remaining_input_samples: u64,
    cancel: &'a CancellationToken,
}

impl PcmOutput<'_> {
    fn check_cancelled(&self) -> Result<()> {
        anyhow::ensure!(!self.cancel.is_cancelled(), "Декодирование voice отменено");
        Ok(())
    }

    fn append(&mut self, frame: &frame::Audio) -> Result<()> {
        self.check_cancelled()?;
        if frame.samples() == 0 {
            return Ok(());
        }

        let size = frame.samples().checked_mul(PCM_SAMPLE_BYTES);
        let next_len = size
            .and_then(|size| self.bytes.len().checked_add(size))
            .filter(|&len| len <= self.limit)
            .context("Voice превышает настроенный предел длительности")?;
        if next_len > self.bytes.capacity() {
            let capacity = self
                .bytes
                .capacity()
                .saturating_mul(2)
                .max(8192)
                .max(next_len)
                .min(self.limit);
            self.bytes
                .try_reserve_exact(capacity - self.bytes.len())
                .context("Не удалось выделить память для PCM")?;
        }
        for sample in frame.plane::<i16>(0) {
            self.bytes.extend_from_slice(&sample.to_le_bytes());
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn mono_wav_fixture(sample_rate: u32, samples: u32) -> Vec<u8> {
    let data_len = samples * PCM_SAMPLE_BYTES as u32;
    let mut wav = Vec::with_capacity(44 + data_len as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes()); // PCM format chunk size
    wav.extend_from_slice(&1_u16.to_le_bytes()); // PCM, mono
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&(sample_rate * PCM_SAMPLE_BYTES as u32).to_le_bytes());
    wav.extend_from_slice(&(PCM_SAMPLE_BYTES as u16).to_le_bytes());
    wav.extend_from_slice(&16_u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.resize(44 + data_len as usize, 0);
    wav
}

#[cfg(test)]
mod ownership_tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn decoded_audio_respects_exact_duration_and_resamples_the_last_frame() -> Result<()> {
        let (owner, file) = TemporaryVoice::create(8002).await?;
        drop(file);
        let cancel = CancellationToken::new();
        let output_rate = 16_000;
        // Include both directions of resampling, with a final incomplete frame.
        for input_rate in [8_000, 16_000, 48_000] {
            std::fs::write(owner.path(), mono_wav_fixture(input_rate, input_rate))?;
            let pcm = decode_audio_file_to_pcm_mono(owner.clone(), output_rate, 1, &cancel).await?;
            assert_eq!(pcm.len(), output_rate as usize * PCM_SAMPLE_BYTES);
            assert!(pcm.iter().all(|&byte| byte == 0));
            std::fs::write(owner.path(), mono_wav_fixture(input_rate, input_rate + 1))?;
            let error = decode_audio_file_to_pcm_mono(owner.clone(), output_rate, 1, &cancel)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("предел длительности"));
        }
        Ok(())
    }

    #[test]
    fn pcm_append_rejects_a_frame_before_exceeding_the_byte_budget() -> Result<()> {
        let sample_count = 2;
        let cancel = CancellationToken::new();
        let mut pcm = PcmOutput {
            bytes: Vec::new(),
            limit: sample_count * PCM_SAMPLE_BYTES,
            remaining_input_samples: 0,
            cancel: &cancel,
        };
        let mut frame = frame::Audio::new(
            ffmpeg::format::Sample::I16(ffmpeg::format::sample::Type::Packed),
            sample_count,
            ChannelLayout::MONO,
        );
        frame.plane_mut::<i16>(0).copy_from_slice(&[42, -42]);
        pcm.append(&frame)?;
        assert_eq!(pcm.bytes, [42, 0, 214, 255]);
        assert!(pcm.append(&frame).is_err());
        assert_eq!(pcm.bytes, [42, 0, 214, 255]);
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_or_unsupported_pcm_decode_does_not_open_the_input() -> Result<()> {
        let (owner, file) = TemporaryVoice::create(8003).await?;
        drop(file);
        std::fs::remove_file(owner.path())?;
        let cancel = CancellationToken::new();
        assert!(
            decode_audio_file_to_pcm_mono(owner.clone(), 48_001, 1, &cancel)
                .await
                .unwrap_err()
                .to_string()
                .contains("частота")
        );
        cancel.cancel();
        assert!(decode_audio_file_to_pcm_mono(owner, 48_000, 1, &cancel)
            .await
            .unwrap_err()
            .to_string()
            .contains("отменено"));
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_decoder_keeps_input_until_blocking_worker_finishes() -> Result<()> {
        let (owner, file) = TemporaryVoice::create(8001).await?;
        drop(file);
        let path = owner.path().to_owned();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worker = tokio::spawn(owner.with_path_blocking(move |path| {
            started_tx.send(()).unwrap();
            release_rx.recv()?;
            assert!(path.exists());
            Ok(())
        }));
        started_rx.await?;
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
        assert!(path.exists());
        release_tx.send(())?;
        tokio::time::timeout(Duration::from_secs(2), async {
            while path.parent().unwrap().exists() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        Ok(())
    }
}
